//! Main window: plain default Win32 controls, CoopAndreas-Server style,
//! arranged like Apple Music (square cover left, title/artist right,
//! transport below, plain text list). Visual style: plain default
//! controls, Light/Dark/Device theme (Settings), no blur/cards.
//! The list is owner-drawn only
//! so each row can show a 32x32 album thumbnail beside its text.

use super::art;
use super::login::{open_login_dialog, WM_LOGIN_DONE};
use super::settings::{
    open_settings_dialog, post_clear_result, WM_CLEAR_CACHE, WM_SETTINGS_CHANGED,
};
use super::player::{Player, WM_PLAYER_ENDED, WM_PLAYER_ERROR};
use super::discord::DiscordRpc;
use super::dpapi;
use super::smtc::{Smtc, WM_SMTC_BUTTON};
use super::theme;
use super::log;
use crate::model::{ListItem, PlaylistEntry, Session, Song};
use crate::net;
use crate::smtc::{MediaAction, PlaybackState};
use crate::cache::{self, CacheMode, RamCache, Settings};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::cell::RefCell;
use std::collections::{HashMap, HashSet, VecDeque};
use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    BitBlt, CreateCompatibleDC, CreateFontW, CreateSolidBrush, DeleteDC, DeleteObject,
    DrawFocusRect, DrawTextW, FillRect, GetStockObject, InvalidateRect, SelectObject, SetBkMode,
    SetTextColor, UpdateWindow, DEFAULT_GUI_FONT, DT_END_ELLIPSIS, DT_LEFT, DT_SINGLELINE,
    DT_VCENTER, HBITMAP, HFONT, SRCCOPY, TRANSPARENT,
};
use windows::Win32::System::Com::{CoInitializeEx, COINIT_APARTMENTTHREADED};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Controls::{
    InitCommonControlsEx, DRAWITEMSTRUCT, ICC_BAR_CLASSES, INITCOMMONCONTROLSEX, ODS_FOCUS,
    ODS_SELECTED, TBM_GETCHANNELRECT, TBM_GETTHUMBRECT, TBM_SETPOS, TBM_SETRANGE, TBS_HORZ,
};
use windows::Win32::UI::Shell::{DefSubclassProc, SetWindowSubclass};

const TBM_GETPOS: u32 = 1024;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetCapture, GetFocus, ReleaseCapture, SetCapture, SetFocus, VK_LEFT, VK_RETURN, VK_RIGHT,
    VK_SPACE,
};
use windows::Win32::UI::WindowsAndMessaging::*;

const ID_SEARCH_EDIT: i32 = 101;
const ID_SEARCH_BTN: i32 = 102;
const ID_PLAYLISTS_BTN: i32 = 103;
const ID_LOGIN_BTN: i32 = 104;
const ID_LOGOUT_BTN: i32 = 105;
const ID_LIST: i32 = 106;
const ID_NOW: i32 = 107;
const ID_PREV: i32 = 108;
const ID_PLAY: i32 = 109;
const ID_NEXT: i32 = 110;
const ID_SEEK: i32 = 111;
const ID_TIME: i32 = 112;
const ID_VOLUME: i32 = 113;
const ID_ACCOUNT: i32 = 114;
const ID_STATUS: i32 = 115;
const ID_OPEN_BTN: i32 = 116;
const ID_ART: i32 = 117;
const ID_TITLE: i32 = 118;
const ID_ARTIST: i32 = 119;
const ID_SETTING_BTN: i32 = 120;
const ID_SHUFFLE_BTN: i32 = 121;
const ID_REPEAT_BTN: i32 = 122;

fn config_path() -> Option<std::path::PathBuf> {
    Some(super::data_dir()?.join("config.txt"))
}

fn load_settings() -> Settings {
    config_path()
        .and_then(|p| std::fs::read_to_string(p).ok())
        .map(|t| Settings::from_config(&t))
        .unwrap_or_default()
}

fn save_settings(settings: Settings) {
    if let Some(path) = config_path() {
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let _ = std::fs::write(path, settings.to_config());
    }
}

/// One background cache download. Jobs run one at a time on a single
/// worker thread; `epoch` is bumped by Clear cache so an in-flight
/// download's result is discarded instead of refilling the cache.
struct CacheJob {
    stem: String,
    url: String,
    mode: CacheMode,
    limit: u64,
    dir: Option<std::path::PathBuf>,
    epoch: u64,
    epoch_ref: Arc<AtomicU64>,
    ram: Arc<Mutex<RamCache>>,
    current: Arc<Mutex<Option<String>>>,
}

/// Background work (cache download, thumbnails, prefetch) runs
/// below normal priority so it never stutters a foreground game
/// on a 2-core laptop.
fn lower_thread_priority() {
    use windows::Win32::System::Threading::{
        GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_BELOW_NORMAL,
    };
    unsafe {
        let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_BELOW_NORMAL);
    }
}

fn spawn_cache_worker() -> mpsc::Sender<CacheJob> {
    let (tx, rx) = mpsc::channel::<CacheJob>();
    std::thread::spawn(move || {
        lower_thread_priority();
        let mut queue: VecDeque<CacheJob> = VecDeque::new();
        loop {
            if queue.is_empty() {
                match rx.recv() {
                    Ok(job) => queue.push_back(job),
                    Err(_) => return,
                }
            }
            while let Ok(job) = rx.try_recv() {
                // Dedup pending jobs for the same song+mode.
                if !queue.iter().any(|j| j.stem == job.stem && j.mode == job.mode) {
                    queue.push_back(job);
                }
            }
            let Some(job) = queue.pop_front() else { continue };
            run_cache_job(job);
        }
    });
    tx
}

fn run_cache_job(job: CacheJob) {
    if job.epoch != job.epoch_ref.load(Ordering::SeqCst) {
        return; // cleared while queued
    }
    let current = job.current.lock().ok().and_then(|g| g.clone());
    let protected: Vec<&str> = [Some(job.stem.as_str()), current.as_deref()]
        .into_iter()
        .flatten()
        .collect();
    match job.mode {
        CacheMode::Storage => {
            let Some(dir) = job.dir else { return };
            if cache::find_cached(&dir, &job.stem).is_some() {
                return;
            }
            if std::fs::create_dir_all(&dir).is_err() {
                return;
            }
            let ext = cache::ext_from_stream_url(&job.url);
            let part = dir.join(format!("{}.{ext}.{}.part", job.stem, part_counter()));
            let dest = dir.join(format!("{}.{ext}", job.stem));
            let dl = net::download_stream_to_file(&job.url, &part, job.limit);
            if let Err(e) = &dl {
                log::log(&format!("cache download failed for {}: {}", job.stem, net::sanitize(e)));
            }
            let ok = dl.is_ok()
                && job.epoch == job.epoch_ref.load(Ordering::SeqCst)
                && std::fs::rename(&part, &dest).is_ok();
            if ok {
                cache::touch(&dir, &job.stem, net::epoch_secs());
                cache::enforce_disk_limit(&dir, job.limit, &protected);
            } else {
                let _ = std::fs::remove_file(&part);
            }
        }
        CacheMode::Ram => {
            if job.ram.lock().map(|r| r.contains(&job.stem)).unwrap_or(true) {
                return;
            }
            let dl = net::download_stream_bytes(&job.url, job.limit);
            if let Err(e) = &dl {
                log::log(&format!("cache download failed for {}: {}", job.stem, net::sanitize(e)));
            }
            if let Ok(bytes) = dl {
                if job.epoch == job.epoch_ref.load(Ordering::SeqCst) {
                    if let Ok(mut ram) = job.ram.lock() {
                        ram.insert(&job.stem, bytes, current.as_deref());
                    }
                }
            }
        }
    }
}
fn part_counter() -> u64 {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    COUNTER.fetch_add(1, Ordering::SeqCst)
}

/// A song ready to play from local storage/RAM.
enum LocalSource {
    File(std::path::PathBuf),
    Bytes(Arc<Vec<u8>>),
}

/// Direct path: resolve via InnerTube (no yt-dlp process), download
/// the whole song into the cache, return the local copy to play.
/// Media Foundation never sees the remote googlevideo URL (it
/// refuses mobile-client URLs; live test 2026-12-23). Runs on a
/// background thread at below-normal priority. `epoch` is the
/// Clear-cache guard for prefetch downloads; a play download passes
/// None so clearing the cache cannot strand the song being started.
#[allow(clippy::too_many_arguments)]
fn fetch_direct_to_cache(
    video_id: &str,
    quality: crate::quality::Quality,
    stem: &str,
    mode: CacheMode,
    limit: u64,
    dir: Option<std::path::PathBuf>,
    ram: Arc<Mutex<RamCache>>,
    current: Arc<Mutex<Option<String>>>,
    epoch: Option<(u64, Arc<AtomicU64>)>,
) -> Result<LocalSource, String> {
    let cleared = |epoch: &Option<(u64, Arc<AtomicU64>)>| {
        epoch
            .as_ref()
            .map(|(e, r)| *e != r.load(Ordering::SeqCst))
            .unwrap_or(false)
    };
    match mode {
        CacheMode::Storage => {
            let dir = dir.ok_or("cache folder is not available")?;
            if let Some(path) = cache::find_cached(&dir, stem) {
                cache::touch(&dir, stem, net::epoch_secs());
                return Ok(LocalSource::File(path));
            }
            std::fs::create_dir_all(&dir).map_err(|e| format!("cache folder: {e}"))?;
            let part = dir.join(format!("{stem}.m4a.{}.part", part_counter()));
            // Direct download with UA/range variants per client
            // (ANDROID_VR, then IOS); attempts are logged without
            // URLs. yt-dlp is the caller's fallback, never used
            // here — prefetch in particular must stay process-free.
            let result = net::download_direct_to_file(
                video_id,
                quality,
                &part,
                limit,
                stem,
                &|line| log::log(line),
            )
            .and_then(|(_bytes, ext)| {
                if cleared(&epoch) {
                    return Err("cache cleared during download".into());
                }
                let dest = dir.join(format!("{stem}.{ext}"));
                match std::fs::rename(&part, &dest) {
                    Ok(()) => Ok(dest),
                    Err(_) if dest.is_file() => Ok(dest), // raced another download
                    Err(e) => Err(format!("cache store: {e}")),
                }
            });
            match result {
                Ok(dest) => {
                    let _ = std::fs::remove_file(&part);
                    cache::touch(&dir, stem, net::epoch_secs());
                    let cur = current.lock().ok().and_then(|g| g.clone());
                    let protected: Vec<&str> =
                        [Some(stem), cur.as_deref()].into_iter().flatten().collect();
                    cache::enforce_disk_limit(&dir, limit, &protected);
                    Ok(LocalSource::File(dest))
                }
                Err(e) => {
                    let _ = std::fs::remove_file(&part);
                    Err(e)
                }
            }
        }
        CacheMode::Ram => {
            if let Ok(mut ram) = ram.lock() {
                if let Some(bytes) = ram.get(stem) {
                    return Ok(LocalSource::Bytes(bytes));
                }
            }
            let (bytes, _ext) = net::download_direct_bytes(
                video_id,
                quality,
                limit,
                stem,
                &|line| log::log(line),
            )?;
            let bytes = Arc::new(bytes);
            if cleared(&epoch) {
                return Err("cache cleared during download".into());
            }
            let cur = current.lock().ok().and_then(|g| g.clone());
            if let Ok(mut ram) = ram.lock() {
                // May decline (song alone over limit); the bytes are
                // still returned so playback can use them once.
                ram.insert_arc(stem, bytes.clone(), cur.as_deref());
            }
            Ok(LocalSource::Bytes(bytes))
        }
    }
}

const SS_BITMAP: u32 = 0x0000_000E;
const SS_CENTERIMAGE: u32 = 0x0000_0200;
const IMAGE_BITMAP: usize = 0;
const ROW_H: i32 = 40;
const THUMB_CACHE_MAX: usize = 64;

const WM_UI_MSG: u32 = WM_APP + 10;
const WM_THEME_REFRESH: u32 = WM_APP + 11;
const TIMER_ID: usize = 1;

enum UiMsg {
    Status(String),
    Items {
        items: Vec<ListItem>,
        heading: String,
    },
    /// yt-dlp fallback resolved a remote stream URL.
    StreamReady {
        gen: u64,
        url: String,
        stem: String,
    },
    /// Direct path downloaded the song; play the local copy.
    LocalReady {
        gen: u64,
        stem: String,
        source: LocalSource,
    },
    /// Direct resolve/download failed; fall back to yt-dlp.
    DirectFailed {
        gen: u64,
        stem: String,
        message: String,
    },
    StreamError {
        gen: u64,
        message: String,
    },
    ThumbReady {
        url: String,
        bytes: Vec<u8>,
    },
    ThumbFailed {
        url: String,
    },
    ArtReady {
        gen: u64,
        bytes: Vec<u8>,
    },
    /// Delayed trigger to prefetch the next song's stream.
    PrefetchTick {
        gen: u64,
    },
    /// Next song finished downloading into the cache.
    PrefetchReady {
        gen: u64,
        stem: String,
    },
    PrefetchFailed {
        stem: String,
        message: String,
    },
}

struct App {
    hwnd: HWND,
    search_edit: HWND,
    list: HWND,
    art_label: HWND,
    title_label: HWND,
    artist_label: HWND,
    play_btn: HWND,
    shuffle_btn: HWND,
    repeat_btn: HWND,
    seek: HWND,
    time_label: HWND,
    volume: HWND,
    account_label: HWND,
    status_label: HWND,
    items: Vec<ListItem>,
    queue: Vec<Song>,
    queue_index: usize,
    session: Option<Session>,
    player: Option<Player>,
    /// Bumped on every play request so a slow stream resolve for a
    /// song the user already skipped is dropped.
    play_gen: u64,
    /// Mirror of play_gen for background threads (yt-dlp gate:
    /// a skipped song waiting for the gate must not spawn).
    play_gen_shared: Arc<AtomicU64>,
    seeking: bool,
    settings: Settings,
    /// Resolved dark/light currently painted (theme setting +
    /// Windows registry for Device).
    dark: bool,
    ram_cache: Arc<Mutex<RamCache>>,
    cache_epoch: Arc<AtomicU64>,
    cache_tx: mpsc::Sender<CacheJob>,
    /// Stem of the song now playing (shared with the cache worker so
    /// eviction never removes it).
    current_stem: Arc<Mutex<Option<String>>>,
    /// Cache file now playing, if any (kept during Clear cache).
    current_cache_path: Option<std::path::PathBuf>,
    art_bmp: Option<HBITMAP>,
    art_gen: u64,
    thumbs: HashMap<String, HBITMAP>,
    thumb_order: VecDeque<String>,
    thumb_pending: HashSet<String>,
    thumb_failed: HashSet<String>,
    /// Stem of the next song already downloaded into the cache.
    prefetched: Option<String>,
    /// Stem currently being prefetched (one at a time).
    prefetch_in_flight: Option<String>,
    /// Stems with a direct download in flight (play or prefetch),
    /// so the same song is never downloaded twice at once.
    downloading: HashSet<String>,
    /// Playback paths already tried for the current song.
    attempts: crate::route::Attempts,
    /// What Media Foundation is playing right now (MF-error retry).
    source_kind: Option<crate::route::SourceKind>,
    /// Stem the current play request is waiting on (its prefetch
    /// download was already in flight when the song changed).
    awaiting_stem: Option<String>,
    /// play_gen a prefetch was already scheduled for (no spam).
    prefetch_scheduled_gen: u64,
    /// Windows media panel (SMTC); None if registration failed.
    smtc: Option<Smtc>,
    /// Discord Rich Presence worker (own thread; silent no-op
    /// when Discord is not running or the toggle is off).
    discord: DiscordRpc,
    /// Last media-key/SMTC action family + when, for dedupe: one
    /// physical press can arrive as both SMTC and WM_APPCOMMAND.
    last_media_action: Option<(u8, std::time::Instant)>,
}

thread_local! {
    static APP: RefCell<Option<App>> = const { RefCell::new(None) };
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

unsafe fn send_msg(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    SendMessageW(hwnd, msg, Some(w), Some(l))
}

unsafe fn set_text(hwnd: HWND, text: &str) {
    let w = wide(text);
    let _ = SetWindowTextW(hwnd, PCWSTR(w.as_ptr()));
}

unsafe fn get_text(hwnd: HWND) -> String {
    let len = GetWindowTextLengthW(hwnd);
    if len <= 0 {
        return String::new();
    }
    let mut buf = vec![0u16; len as usize + 1];
    let n = GetWindowTextW(hwnd, &mut buf);
    String::from_utf16_lossy(&buf[..n.max(0) as usize])
}

unsafe fn make_control(
    parent: HWND,
    class: PCWSTR,
    text: &str,
    style: WINDOW_STYLE,
    x: i32,
    y: i32,
    wdt: i32,
    hgt: i32,
    id: i32,
) -> HWND {
    let hinstance = GetModuleHandleW(None).unwrap_or_default();
    let text_w = wide(text);
    let hwnd = CreateWindowExW(
        WINDOW_EX_STYLE::default(),
        class,
        PCWSTR(text_w.as_ptr()),
        WS_CHILD | WS_VISIBLE | style,
        x,
        y,
        wdt,
        hgt,
        Some(parent),
        Some(HMENU(id as isize as *mut core::ffi::c_void)),
        Some(hinstance.into()),
        None,
    )
    .unwrap_or_default();
    let font = HFONT(GetStockObject(DEFAULT_GUI_FONT).0);
    let _ = send_msg(hwnd, WM_SETFONT, WPARAM(font.0 as usize), LPARAM(1));
    hwnd
}

fn post(hwnd: isize, msg: UiMsg) {
    unsafe {
        let _ = PostMessageW(
            Some(HWND(hwnd as *mut core::ffi::c_void)),
            WM_UI_MSG,
            WPARAM(0),
            LPARAM(Box::into_raw(Box::new(msg)) as isize),
        );
    }
}

fn fmt_time(secs: f64) -> String {
    if !secs.is_finite() || secs < 0.0 {
        return "0:00".into();
    }
    let s = secs as u64;
    format!("{}:{:02}", s / 60, s % 60)
}

impl App {
    fn status(&self, text: &str) {
        unsafe { set_text(self.status_label, text) }
    }

    fn smtc_status(&self, state: PlaybackState) {
        if let Some(smtc) = &self.smtc {
            smtc.set_status(state);
        }
    }

    /// Post the current song to Discord Rich Presence. Position
    /// override for seek/start, where the player's own position
    /// still lags the target.
    fn discord_presence(&self, playing: bool, position: Option<f64>) {
        let Some(song) = self.current_song() else {
            self.discord.update(None);
            return;
        };
        let (pos, dur) = match &self.player {
            Some(p) => {
                let d = p.duration();
                (
                    position.unwrap_or_else(|| p.position()),
                    if d > 0.0 {
                        d
                    } else {
                        crate::discord::parse_duration_secs(&song.duration)
                    },
                )
            }
            None => (0.0, crate::discord::parse_duration_secs(&song.duration)),
        };
        self.discord.update(Some(crate::discord::Presence {
            title: song.title,
            artist: song.artist,
            video_id: song.video_id,
            thumbnail_url: song.thumbnail_url,
            position_secs: pos,
            duration_secs: dur,
            playing,
            taken_at_epoch: net::epoch_secs(),
        }));
    }

    fn discord_clear(&self) {
        self.discord.update(None);
    }

    fn rand_u64(&self) -> u64 {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(0);
        nanos ^ (self.play_gen.wrapping_mul(0x9E37_79B9_7F4A_7C15))
    }

    /// Next button / media key / Right arrow.
    fn play_next_manual(&mut self) {
        if self.queue.is_empty() {
            return;
        }
        match crate::queue::manual_next(
            self.queue.len(),
            self.queue_index,
            self.settings.shuffle,
            self.settings.repeat,
            self.rand_u64(),
        ) {
            Some(idx) => self.play_queue_index(idx),
            None => self.play_queue_index(self.queue.len()),
        }
    }

    /// Song ended by itself: shuffle/repeat decide what follows.
    fn play_next_auto(&mut self) {
        if self.queue.is_empty() {
            return;
        }
        match crate::queue::auto_next(
            self.queue.len(),
            self.queue_index,
            self.settings.shuffle,
            self.settings.repeat,
            self.rand_u64(),
        ) {
            Some(idx) => self.play_queue_index(idx),
            None => self.play_queue_index(self.queue.len()),
        }
    }

    fn refresh_transport_labels(&self) {
        unsafe {
            set_text(
                self.shuffle_btn,
                if self.settings.shuffle {
                    "Shuffle: On"
                } else {
                    "Shuffle: Off"
                },
            );
            set_text(
                self.repeat_btn,
                &format!("Repeat: {}", self.settings.repeat.label()),
            );
        }
    }

    fn toggle_shuffle(&mut self) {
        self.settings.shuffle = !self.settings.shuffle;
        save_settings(self.settings);
        self.refresh_transport_labels();
        self.status(if self.settings.shuffle {
            "Shuffle on."
        } else {
            "Shuffle off."
        });
    }

    fn cycle_repeat(&mut self) {
        self.settings.repeat = self.settings.repeat.cycle();
        save_settings(self.settings);
        self.refresh_transport_labels();
        self.status(&format!("Repeat: {}.", self.settings.repeat.label()));
    }

    /// SMTC panel button / keyboard media key. Deduped per family
    /// within 350 ms so one press never toggles twice.
    fn media_action(&mut self, action: MediaAction) {
        let now = std::time::Instant::now();
        if let Some((family, at)) = self.last_media_action {
            if family == action.family()
                && now.duration_since(at) < std::time::Duration::from_millis(350)
            {
                return;
            }
        }
        self.last_media_action = Some((action.family(), now));
        match action {
            MediaAction::Play => {
                if self.queue.is_empty()
                    || self.player.as_ref().map(|p| p.is_paused()).unwrap_or(false)
                {
                    self.toggle_play();
                }
            }
            MediaAction::Pause => {
                if self.player.as_ref().map(|p| !p.is_paused()).unwrap_or(false)
                    && !self.queue.is_empty()
                {
                    self.toggle_play();
                }
            }
            MediaAction::Toggle => self.toggle_play(),
            MediaAction::Stop => {
                if let Some(player) = &self.player {
                    player.pause();
                }
                unsafe { set_text(self.play_btn, "Play") }
                self.status("Stopped.");
                self.smtc_status(PlaybackState::Stopped);
                self.discord_clear();
            }
            MediaAction::Next => self.play_next_manual(),
            MediaAction::Previous => {
                let prev = self.queue_index.saturating_sub(1);
                self.play_queue_index(prev);
            }
        }
    }

    fn refresh_account(&self) {
        let text = match &self.session {
            Some(s) if !s.account_name.is_empty() => {
                format!("Logged in as {} ({})", s.account_name, s.account_email)
            }
            Some(_) => "Logged in (Google account)".to_string(),
            None => "Not logged in.".to_string(),
        };
        unsafe { set_text(self.account_label, &text) }
    }

    fn show_items(&mut self, items: Vec<ListItem>, heading: &str) {
        self.items = items;
        unsafe {
            // Redraw off during the bulk fill: with an owner-draw list,
            // LB_ADDSTRING otherwise sends WM_DRAWITEM synchronously to
            // the parent while the APP RefCell is still borrowed by the
            // WM_UI_MSG handler, and the draw handler panics with
            // "RefCell already borrowed" (live crash opening a playlist).
            let _ = send_msg(self.list, WM_SETREDRAW, WPARAM(0), LPARAM(0));
            let _ = send_msg(self.list, LB_RESETCONTENT, WPARAM(0), LPARAM(0));
            for item in &self.items {
                let w = wide(&item.display());
                let _ = send_msg(
                    self.list,
                    LB_ADDSTRING,
                    WPARAM(0),
                    LPARAM(w.as_ptr() as isize),
                );
            }
            let _ = send_msg(self.list, WM_SETREDRAW, WPARAM(1), LPARAM(0));
            // Paint (and thus WM_DRAWITEM) happens after this handler
            // returns and the borrow is released.
            let _ = InvalidateRect(Some(self.list), None, false);
        }
        self.status(&format!("{heading} — {} items. Double-click to open/play.", self.items.len()));
    }

    fn selected_index(&self) -> Option<usize> {
        let sel = unsafe { send_msg(self.list, LB_GETCURSEL, WPARAM(0), LPARAM(0)) };
        if sel.0 < 0 {
            None
        } else {
            Some(sel.0 as usize)
        }
    }

    fn do_search(&mut self) {
        let query = unsafe { get_text(self.search_edit) }.trim().to_string();
        if query.is_empty() {
            self.status("Type a song title first.");
            return;
        }
        self.status(&format!("Searching \"{query}\"..."));
        let hwnd = self.hwnd.0 as isize;
        let session = self.session.clone();
        std::thread::spawn(move || {
            match net::search(&query, session.as_ref()) {
                Ok(songs) => post(
                    hwnd,
                    UiMsg::Items {
                        items: songs.into_iter().map(ListItem::Song).collect(),
                        heading: format!("Search results \"{query}\""),
                    },
                ),
                Err(e) => post(hwnd, UiMsg::Status(format!("Search failed: {e}"))),
            }
        });
    }

    fn open_browse(&mut self, entry: PlaylistEntry) {
        if self.session.is_none() && entry.browse_id != "FEmusic_mixed_for_you" {
            // Library pages need the account; mixed may still answer.
        }
        self.status(&format!("Opening {}...", entry.title));
        let hwnd = self.hwnd.0 as isize;
        let session = self.session.clone();
        let browse_id = entry.browse_id.clone();
        let title = entry.title.clone();
        std::thread::spawn(move || {
            // Playlist pages take params=wAEB in SimpMusic's playlist().
            let params = if browse_id.starts_with("VL") {
                Some("wAEB")
            } else {
                None
            };
            match net::browse(&browse_id, params, session.as_ref()) {
                Ok(items) => post(
                    hwnd,
                    UiMsg::Items {
                        items,
                        heading: title,
                    },
                ),
                Err(e) => post(hwnd, UiMsg::Status(format!("Failed to open playlist: {e}"))),
            }
        });
    }

    fn show_library(&mut self) {
        if self.session.is_none() {
            self.status("Not logged in. Press QR Login first.");
            return;
        }
        self.status("Loading your playlists...");
        let hwnd = self.hwnd.0 as isize;
        let session = self.session.clone();
        std::thread::spawn(move || {
            // Always fetched fresh, shown in exact server order
            // (new playlists included); shortcuts appended after.
            match net::browse("FEmusic_liked_playlists", None, session.as_ref()) {
                Ok(found) => {
                    let mut items: Vec<ListItem> = found
                        .into_iter()
                        .filter(|i| matches!(i, ListItem::Playlist(_)))
                        .collect();
                    for special in [
                        PlaylistEntry {
                            browse_id: "VLLM".into(),
                            thumbnail_url: None,
                            title: "Liked Songs".into(),
                            subtitle: String::new(),
                        },
                        PlaylistEntry {
                            browse_id: "FEmusic_mixed_for_you".into(),
                            thumbnail_url: None,
                            title: "Mixed for You".into(),
                            subtitle: String::new(),
                        },
                    ] {
                        if !items.iter().any(|i| {
                            matches!(i, ListItem::Playlist(p) if p.browse_id == special.browse_id)
                        }) {
                            items.push(ListItem::Playlist(special));
                        }
                    }
                    post(
                        hwnd,
                        UiMsg::Items {
                            items,
                            heading: "My Playlists".into(),
                        },
                    );
                }
                Err(e) => post(
                    hwnd,
                    UiMsg::Status(format!("Failed to load your playlists: {e}")),
                ),
            }
        });
    }

    fn play_queue_index(&mut self, index: usize) {
        if index >= self.queue.len() {
            self.status("Queue finished.");
            unsafe { set_text(self.play_btn, "Play") }
            self.smtc_status(PlaybackState::Stopped);
            self.discord_clear();
            return;
        }
        self.queue_index = index;
        let song = self.queue[index].clone();
        self.play_gen += 1;
        self.play_gen_shared.store(self.play_gen, Ordering::SeqCst);
        let gen = self.play_gen;
        self.set_now(&song.title, &song.artist, song.thumbnail_url.as_deref());
        if let Some(smtc) = &self.smtc {
            smtc.set_metadata(&song.title, &song.artist, song.thumbnail_url.as_deref());
        }
        self.smtc_status(PlaybackState::Loading);
        unsafe { set_text(self.play_btn, "Pause") }
        let stem = cache::key_stem(&song.video_id, self.settings.quality);
        if let Ok(mut cur) = self.current_stem.lock() {
            *cur = Some(stem.clone());
        }
        self.current_cache_path = None;
        self.attempts = crate::route::Attempts::new();
        self.source_kind = None;
        self.awaiting_stem = None;
        // A prefetched next song that is not this song is stale
        // (manual pick / queue change): drop it, RAM bytes included.
        if let Some(old) = self.prefetched.take() {
            if old != stem {
                self.drop_prefetched(&old);
            }
        }
        // Cache hit (includes a prefetched next song): play straight
        // from storage/RAM, no resolve, no download.
        if self.play_from_cache(&stem) {
            return;
        }
        // Its prefetch download is already running: wait for it
        // instead of downloading the same song twice.
        if self.downloading.contains(&stem) {
            self.awaiting_stem = Some(stem);
            self.status("Loading stream...");
            return;
        }
        self.status("Loading stream...");
        self.start_direct_download(gen, &song, stem);
    }

    /// Drop a stale prefetched entry. Storage files simply stay in
    /// the cache under LRU; RAM bytes are removed at once so only
    /// the one relevant prefetched song ever sits in memory.
    fn drop_prefetched(&mut self, stem: &str) {
        if self.settings.cache_mode == CacheMode::Ram {
            if let Ok(mut ram) = self.ram_cache.lock() {
                ram.remove(stem);
            }
        }
    }

    /// Play `stem` from the cache if present. Returns true on a hit.
    fn play_from_cache(&mut self, stem: &str) -> bool {
        match self.settings.cache_mode {
            CacheMode::Storage => {
                if let Some(dir) = super::data_dir().map(|d| cache::cache_dir(&d)) {
                    if let Some(path) = cache::find_cached(&dir, stem) {
                        cache::touch(&dir, stem, net::epoch_secs());
                        self.current_cache_path = Some(path.clone());
                        self.start_playing(
                            &cache::path_to_file_url(&path),
                            crate::route::SourceKind::Local,
                            true,
                        );
                        return true;
                    }
                }
                false
            }
            CacheMode::Ram => {
                let hit = self.ram_cache.lock().ok().and_then(|mut ram| ram.get(stem));
                match hit {
                    Some(bytes) => {
                        self.start_playing_bytes(&bytes, stem, true);
                        true
                    }
                    None => false,
                }
            }
        }
    }

    /// Direct path for the song being started: resolve + download
    /// into the cache on a low-priority thread, then play local.
    /// Any failure falls back to yt-dlp streaming.
    fn start_direct_download(&mut self, gen: u64, song: &Song, stem: String) {
        self.attempts.mark(crate::route::PlayPath::DirectDownload);
        self.downloading.insert(stem.clone());
        let hwnd = self.hwnd.0 as isize;
        let video_id = song.video_id.clone();
        let quality = self.settings.quality;
        let mode = self.settings.cache_mode;
        let limit = self.settings.cache_limit.bytes();
        let dir = super::data_dir().map(|d| cache::cache_dir(&d));
        let ram = self.ram_cache.clone();
        let current = self.current_stem.clone();
        std::thread::spawn(move || {
            lower_thread_priority();
            match fetch_direct_to_cache(
                &video_id, quality, &stem, mode, limit, dir, ram, current, None,
            ) {
                Ok(source) => post(hwnd, UiMsg::LocalReady { gen, stem, source }),
                Err(message) => post(hwnd, UiMsg::DirectFailed { gen, stem, message }),
            }
        });
    }

    /// yt-dlp fallback: resolve a remote stream URL (below-normal
    /// priority process) and stream it, caching in the background.
    /// A global gate in net.rs allows only one yt-dlp process in
    /// the whole app; if this song is skipped while waiting for
    /// the gate, no process is spawned for it at all.
    fn start_ytdlp_stream(&mut self, gen: u64, song: &Song, stem: String) {
        self.attempts.mark(crate::route::PlayPath::YtdlpStream);
        let hwnd = self.hwnd.0 as isize;
        let video_id = song.video_id.clone();
        let quality = self.settings.quality;
        let play_gen_shared = self.play_gen_shared.clone();
        std::thread::spawn(move || {
            lower_thread_priority();
            let still_wanted =
                || play_gen_shared.load(Ordering::SeqCst) == gen;
            match net::resolve_stream_ytdlp(&video_id, quality, &still_wanted, &|msg| {
                log::log(msg)
            }) {
                Ok(url) => post(hwnd, UiMsg::StreamReady { gen, url, stem }),
                Err(e) => post(hwnd, UiMsg::StreamError { gen, message: e }),
            }
        });
    }

    fn current_song(&self) -> Option<Song> {
        self.queue.get(self.queue_index).cloned()
    }

    fn apply_volume(&self) {
        if let Some(player) = &self.player {
            let vol = unsafe { send_msg(self.volume, TBM_GETPOS, WPARAM(0), LPARAM(0)) }.0;
            player.set_volume(vol as f64 / 100.0);
        }
    }

    fn start_playing(
        &mut self,
        source: &str,
        kind: crate::route::SourceKind,
        from_cache: bool,
    ) {
        let Some(player) = &self.player else {
            self.status("Media Foundation player is not available.");
            self.smtc_status(PlaybackState::Stopped);
            self.discord_clear();
            return;
        };
        if let Err(e) = player.set_source(source) {
            // Synchronous MF failure: same one-shot retry through
            // the untried path as an async MF error event.
            log::log(&format!("set_source failed: {e}"));
            self.source_kind = Some(kind);
            self.on_player_error();
            return;
        }
        self.apply_volume();
        player.play();
        self.source_kind = Some(kind);
        self.status(if from_cache { "Playing (cache)." } else { "Playing." });
        self.smtc_status(PlaybackState::Playing);
        self.discord_presence(true, Some(0.0));
        self.schedule_prefetch();
    }

    fn start_playing_bytes(&mut self, bytes: &[u8], _stem: &str, from_cache: bool) {
        let Some(player) = &self.player else {
            self.status("Media Foundation player is not available.");
            self.smtc_status(PlaybackState::Stopped);
            self.discord_clear();
            return;
        };
        if let Err(e) = player.set_source_bytes(bytes) {
            // Synchronous MF failure (e.g. E_POINTER from an empty
            // byte-stream URL) must not end playback: retry once
            // via yt-dlp, exactly like an async MF error event.
            log::log(&format!("set_source_bytes failed: {e}"));
            self.source_kind = Some(crate::route::SourceKind::Local);
            self.on_player_error();
            return;
        }
        self.apply_volume();
        player.play();
        self.source_kind = Some(crate::route::SourceKind::Local);
        self.status(if from_cache { "Playing (cache)." } else { "Playing." });
        self.smtc_status(PlaybackState::Playing);
        self.discord_presence(true, Some(0.0));
        self.schedule_prefetch();
    }

    /// A few seconds into the current song, download the next
    /// song into the cache in the background (low priority) so the
    /// song change is a plain cache hit. One schedule per song;
    /// failures are silent and the normal play path still works.
    fn schedule_prefetch(&mut self) {
        if self.prefetch_scheduled_gen == self.play_gen {
            return;
        }
        self.prefetch_scheduled_gen = self.play_gen;
        let gen = self.play_gen;
        let hwnd = self.hwnd.0 as isize;
        std::thread::spawn(move || {
            lower_thread_priority();
            std::thread::sleep(std::time::Duration::from_secs(3));
            post(hwnd, UiMsg::PrefetchTick { gen });
        });
    }

    fn next_stem(&self) -> Option<String> {
        self.queue
            .get(self.queue_index + 1)
            .map(|s| cache::key_stem(&s.video_id, self.settings.quality))
    }

    fn on_prefetch_tick(&mut self, gen: u64) {
        if gen != self.play_gen {
            return; // song already changed
        }
        let Some(next) = self.queue.get(self.queue_index + 1).cloned() else {
            return;
        };
        let stem = cache::key_stem(&next.video_id, self.settings.quality);
        let cached = match self.settings.cache_mode {
            CacheMode::Storage => super::data_dir()
                .map(|d| cache::cache_dir(&d))
                .map(|dir| cache::find_cached(&dir, &stem).is_some())
                .unwrap_or(false),
            CacheMode::Ram => self
                .ram_cache
                .lock()
                .map(|r| r.contains(&stem))
                .unwrap_or(false),
        };
        if !crate::prefetch::should_prefetch(
            Some(&stem),
            cached,
            self.prefetched.as_deref(),
            self.prefetch_in_flight.as_deref(),
        ) || self.downloading.contains(&stem)
        {
            return;
        }
        self.prefetch_in_flight = Some(stem.clone());
        self.downloading.insert(stem.clone());
        let hwnd = self.hwnd.0 as isize;
        let quality = self.settings.quality;
        let mode = self.settings.cache_mode;
        let limit = self.settings.cache_limit.bytes();
        let dir = super::data_dir().map(|d| cache::cache_dir(&d));
        let ram = self.ram_cache.clone();
        let current = self.current_stem.clone();
        let epoch = Some((self.cache_epoch.load(Ordering::SeqCst), self.cache_epoch.clone()));
        std::thread::spawn(move || {
            lower_thread_priority();
            match fetch_direct_to_cache(
                &next.video_id, quality, &stem, mode, limit, dir, ram, current, epoch,
            ) {
                Ok(_) => post(hwnd, UiMsg::PrefetchReady { gen, stem }),
                Err(message) => post(hwnd, UiMsg::PrefetchFailed { stem, message }),
            }
        });
    }

    fn on_prefetch_ready(&mut self, gen: u64, stem: String) {
        self.downloading.remove(&stem);
        if self.prefetch_in_flight.as_deref() == Some(stem.as_str()) {
            self.prefetch_in_flight = None;
        }
        // The song changed to this one while it was downloading:
        // play it from the cache now.
        if self.awaiting_stem.as_deref() == Some(stem.as_str()) {
            self.awaiting_stem = None;
            if self.play_from_cache(&stem) {
                return;
            }
            // Downloaded but not found (cleared/evicted meanwhile):
            // fall through to the yt-dlp fallback for this song.
            self.attempts.mark(crate::route::PlayPath::DirectDownload);
            if let Some(song) = self.current_song() {
                let gen = self.play_gen;
                self.start_ytdlp_stream(gen, &song, stem);
            }
            return;
        }
        if gen != self.play_gen {
            // Queue moved on while downloading: stale prefetch.
            self.drop_prefetched(&stem);
            return;
        }
        let next = self.next_stem();
        if crate::prefetch::accept(&stem, next.as_deref()) {
            self.prefetched = Some(stem);
        } else {
            self.drop_prefetched(&stem);
        }
    }

    fn on_prefetch_failed(&mut self, stem: String, message: String) {
        // Prefetch is direct-only and silent in the UI, but the
        // log keeps the (sanitized) reason for diagnosis.
        log::log(&format!("prefetch failed for {stem}: {}", net::sanitize(&message)));
        self.downloading.remove(&stem);
        if self.prefetch_in_flight.as_deref() == Some(stem.as_str()) {
            self.prefetch_in_flight = None;
        }
        // Waiting on this download to start the current song: the
        // direct path just failed, so use the yt-dlp fallback.
        if self.awaiting_stem.as_deref() == Some(stem.as_str()) {
            self.awaiting_stem = None;
            self.attempts.mark(crate::route::PlayPath::DirectDownload);
            if let Some(song) = self.current_song() {
                let gen = self.play_gen;
                self.status("Loading stream...");
                self.start_ytdlp_stream(gen, &song, stem);
            }
        }
    }

    fn on_local_ready(&mut self, gen: u64, stem: String, source: LocalSource) {
        self.downloading.remove(&stem);
        if gen != self.play_gen {
            // User skipped, unless this play request is waiting on
            // that very download (started by an earlier request).
            if self.awaiting_stem.as_deref() == Some(stem.as_str()) {
                self.awaiting_stem = None;
                self.play_from_cache(&stem);
            }
            return;
        }
        self.awaiting_stem = None;
        match source {
            LocalSource::File(path) => {
                self.current_cache_path = Some(path.clone());
                self.start_playing(
                    &cache::path_to_file_url(&path),
                    crate::route::SourceKind::Local,
                    false,
                );
            }
            LocalSource::Bytes(bytes) => {
                self.start_playing_bytes(&bytes, &stem, false);
            }
        }
    }

    fn on_direct_failed(&mut self, gen: u64, stem: String, message: String) {
        self.downloading.remove(&stem);
        log::log(&format!("direct path failed for {stem}: {}", net::sanitize(&message)));
        if gen != self.play_gen && self.awaiting_stem.as_deref() != Some(stem.as_str()) {
            return;
        }
        self.awaiting_stem = None;
        match self.attempts.on_direct_failure() {
            Some(crate::route::PlayPath::YtdlpStream) => {
                if let Some(song) = self.current_song() {
                    let gen = self.play_gen;
                    self.start_ytdlp_stream(gen, &song, stem);
                }
            }
            _ => {
                self.status(&message);
                unsafe { set_text(self.play_btn, "Play") }
                self.smtc_status(PlaybackState::Stopped);
            }
        }
    }

    fn enqueue_cache(&self, stem: String, url: String) {
        let _ = self.cache_tx.send(CacheJob {
            stem,
            url,
            mode: self.settings.cache_mode,
            limit: self.settings.cache_limit.bytes(),
            dir: super::data_dir().map(|d| cache::cache_dir(&d)),
            epoch: self.cache_epoch.load(Ordering::SeqCst),
            epoch_ref: self.cache_epoch.clone(),
            ram: self.ram_cache.clone(),
            current: self.current_stem.clone(),
        });
    }

    fn play_from_list(&mut self, list_index: usize) {
        match self.items.get(list_index).cloned() {
            Some(ListItem::Playlist(entry)) => self.open_browse(entry),
            Some(ListItem::Song(song)) => {
                self.queue = self
                    .items
                    .iter()
                    .filter_map(|i| match i {
                        ListItem::Song(s) => Some(s.clone()),
                        _ => None,
                    })
                    .collect();
                let idx = self
                    .queue
                    .iter()
                    .position(|s| s.video_id == song.video_id)
                    .unwrap_or(0);
                self.play_queue_index(idx);
            }
            None => {}
        }
    }

    fn toggle_play(&mut self) {
        let Some(player) = &self.player else {
            self.status("Media Foundation player is not available.");
            return;
        };
        if self.queue.is_empty() {
            if let Some(idx) = self.selected_index() {
                self.play_from_list(idx);
            } else {
                self.status("Select a song first, then press Play.");
            }
            return;
        }
        if player.is_paused() {
            player.play();
            unsafe { set_text(self.play_btn, "Pause") }
            self.status("Playing.");
            self.smtc_status(PlaybackState::Playing);
            self.discord_presence(true, None);
        } else {
            player.pause();
            unsafe { set_text(self.play_btn, "Play") }
            self.status("Pause.");
            self.smtc_status(PlaybackState::Paused);
            self.discord_presence(false, None);
        }
    }

    fn on_stream_ready(&mut self, gen: u64, url: String, stem: String) {
        if gen != self.play_gen {
            return; // user already skipped
        }
        // Title/artist/cover were set when the song was queued.
        self.start_playing(&url, crate::route::SourceKind::RemoteYtdlp, false);
        // Cache this song in the background (one download at a time)
        // so the next play is instant. Failure never disturbs playback.
        self.enqueue_cache(stem, url);
    }

    /// Media Foundation refused the current source: retry once
    /// through the path not yet tried for this song (remote yt-dlp
    /// stream -> direct download to local; local copy -> yt-dlp
    /// stream, dropping the refused cache entry first). Attempts
    /// are tracked per song, so this can never loop.
    fn on_player_error(&mut self) {
        let Some(kind) = self.source_kind else {
            self.status("Media Foundation error while playing the stream.");
            return;
        };
        let Some(song) = self.current_song() else {
            self.status("Media Foundation error while playing the stream.");
            return;
        };
        let stem = cache::key_stem(&song.video_id, self.settings.quality);
        let gen = self.play_gen;
        match self.attempts.on_mf_error(kind) {
            Some(crate::route::PlayPath::DirectDownload) => {
                self.source_kind = None;
                self.status("Loading stream...");
                if self.downloading.contains(&stem) {
                    self.awaiting_stem = Some(stem);
                } else {
                    self.start_direct_download(gen, &song, stem);
                }
            }
            Some(crate::route::PlayPath::YtdlpStream) => {
                // The local copy was refused; do not serve it again.
                if let Some(path) = self.current_cache_path.take() {
                    let _ = std::fs::remove_file(path);
                }
                if let Ok(mut ram) = self.ram_cache.lock() {
                    ram.remove(&stem);
                }
                self.source_kind = None;
                self.status("Loading stream...");
                self.start_ytdlp_stream(gen, &song, stem);
            }
            _ => {
                self.source_kind = None;
                self.status("Media Foundation error while playing the stream.");
                unsafe { set_text(self.play_btn, "Play") }
                self.smtc_status(PlaybackState::Stopped);
                self.discord_clear();
            }
        }
    }

    fn apply_settings(&mut self, settings: Settings) {
        let discord_changed = settings.discord_rpc != self.settings.discord_rpc;
        if settings.quality != self.settings.quality
            || settings.cache_mode != self.settings.cache_mode
        {
            // Prefetched song is for the old quality/mode; drop it.
            if let Some(old) = self.prefetched.take() {
                self.drop_prefetched(&old);
            }
        }
        self.settings = settings;
        save_settings(settings);
        if discord_changed {
            self.discord.set_enabled(settings.discord_rpc);
            if settings.discord_rpc
                && !self.queue.is_empty()
                && self.source_kind.is_some()
            {
                let playing = self
                    .player
                    .as_ref()
                    .map(|p| !p.is_paused())
                    .unwrap_or(false);
                self.discord_presence(playing, None);
            }
        }
        let dark = theme::resolve(settings.theme);
        if dark != self.dark {
            self.dark = dark;
            theme::set_current(dark);
            // Sets titlebar/control themes + async invalidate only;
            // no synchronous paint into this borrowed handler.
            theme::apply_and_invalidate(self.hwnd);
        }
        let current = self.current_stem.lock().ok().and_then(|g| g.clone());
        if let Ok(mut ram) = self.ram_cache.lock() {
            ram.set_limit(settings.cache_limit.bytes(), current.as_deref());
        }
        if settings.cache_mode == CacheMode::Storage {
            if let Some(dir) = super::data_dir().map(|d| cache::cache_dir(&d)) {
                let limit = settings.cache_limit.bytes();
                std::thread::spawn(move || {
                    let protected: Vec<&str> = current.as_deref().into_iter().collect();
                    cache::enforce_disk_limit(&dir, limit, &protected);
                });
            }
        }
        self.status("Settings saved.");
    }

    fn clear_cache(&mut self) -> String {
        // Discard any queued/in-flight cache download result.
        self.cache_epoch.fetch_add(1, Ordering::SeqCst);
        self.prefetched = None;
        match self.settings.cache_mode {
            CacheMode::Storage => {
                let Some(dir) = super::data_dir().map(|d| cache::cache_dir(&d)) else {
                    return "Cache folder is not available.".into();
                };
                let (freed, remaining) =
                    cache::clear_disk(&dir, self.current_cache_path.as_deref());
                if remaining > 0 {
                    format!(
                        "Cache cleared ({}). {remaining} file kept (playing or in use).",
                        cache::fmt_mb(freed)
                    )
                } else {
                    format!("Cache cleared ({}).", cache::fmt_mb(freed))
                }
            }
            CacheMode::Ram => {
                let freed = self.ram_cache.lock().map(|mut r| r.clear()).unwrap_or(0);
                format!("Cache cleared ({}).", cache::fmt_mb(freed))
            }
        }
    }

    fn on_timer(&mut self) {
        let Some(player) = &self.player else { return };
        let pos = player.position();
        let dur = player.duration();
        if !self.seeking && dur > 0.0 {
            let v = ((pos / dur) * 1000.0) as isize;
            unsafe {
                let _ = send_msg(self.seek, TBM_SETPOS, WPARAM(1), LPARAM(v));
            }
        }
        // While dragging, the label follows the thumb, not the player.
        let shown = if self.seeking && dur > 0.0 {
            let v = unsafe { send_msg(self.seek, TBM_GETPOS, WPARAM(0), LPARAM(0)) }.0;
            dur * v as f64 / 1000.0
        } else {
            pos
        };
        unsafe {
            set_text(
                self.time_label,
                &format!("{} / {}", fmt_time(shown), fmt_time(dur)),
            )
        }
    }


    /// Lazy 32x32 row thumbnail: fetch in background once per URL.
    fn request_thumb(&mut self, url: &str) {
        if self.thumbs.contains_key(url)
            || self.thumb_pending.contains(url)
            || self.thumb_failed.contains(url)
        {
            return;
        }
        self.thumb_pending.insert(url.to_string());
        let hwnd = self.hwnd.0 as isize;
        let url = url.to_string();
        std::thread::spawn(move || {
            lower_thread_priority();
            match net::fetch_bytes(&url) {
                Ok(bytes) => post(hwnd, UiMsg::ThumbReady { url, bytes }),
                Err(_) => post(hwnd, UiMsg::ThumbFailed { url }),
            }
        });
    }

    fn on_thumb_ready(&mut self, url: String, bytes: Vec<u8>) {
        self.thumb_pending.remove(&url);
        match art::decode_to_hbitmap(&bytes, 32) {
            Some(bmp) => {
                if let Some(old) = self.thumbs.insert(url.clone(), bmp) {
                    unsafe {
                        let _ = DeleteObject(old.into());
                    }
                }
                self.thumb_order.retain(|u| u != &url);
                self.thumb_order.push_back(url);
                while self.thumbs.len() > THUMB_CACHE_MAX {
                    let Some(evict) = self.thumb_order.pop_front() else {
                        break;
                    };
                    if let Some(bmp) = self.thumbs.remove(&evict) {
                        unsafe {
                            let _ = DeleteObject(bmp.into());
                        }
                    }
                }
                unsafe {
                    let _ = InvalidateRect(Some(self.list), None, false);
                }
            }
            None => {
                self.thumb_failed.insert(url);
            }
        }
    }

    /// 120x120 now-playing cover; only one bitmap kept.
    fn request_art(&mut self, url: Option<&str>) {
        self.art_gen += 1;
        let gen = self.art_gen;
        let Some(url) = url else {
            self.set_art_bitmap(None);
            return;
        };
        let hwnd = self.hwnd.0 as isize;
        let url = url.to_string();
        std::thread::spawn(move || {
            lower_thread_priority();
            if let Ok(bytes) = net::fetch_bytes(&url) {
                post(hwnd, UiMsg::ArtReady { gen, bytes });
            }
        });
    }

    fn set_art_bitmap(&mut self, bmp: Option<HBITMAP>) {
        unsafe {
            let _ = send_msg(
                self.art_label,
                STM_SETIMAGE,
                WPARAM(IMAGE_BITMAP),
                LPARAM(bmp.map(|b| b.0 as isize).unwrap_or(0)),
            );
        }
        if let Some(old) = self.art_bmp.replace(bmp.unwrap_or_default()) {
            if !old.is_invalid() {
                unsafe {
                    let _ = DeleteObject(old.into());
                }
            }
        }
        if bmp.is_none() {
            self.art_bmp = None;
        }
    }

    fn set_now(&mut self, title: &str, artist: &str, thumbnail_url: Option<&str>) {
        unsafe {
            set_text(self.title_label, title);
            set_text(self.artist_label, artist);
        }
        self.request_art(thumbnail_url);
    }

    /// Owner-draw one list row: 32x32 cover (or plain gray box) + text.
    /// Returns a thumbnail URL that still needs lazy loading.
    fn draw_item(&self, dis: &DRAWITEMSTRUCT) -> Option<String> {
        if dis.itemID == u32::MAX {
            return None;
        }
        let idx = dis.itemID as usize;
        let item = self.items.get(idx)?;
        let (text, thumb_url) = match item {
            ListItem::Song(song) => (song.display(), song.thumbnail_url.clone()),
            ListItem::Playlist(pl) => (pl.display(), pl.thumbnail_url.clone()),
        };
        let selected = dis.itemState.0 & ODS_SELECTED.0 != 0;
        let palette = theme::palette();
        unsafe {
            let bg = CreateSolidBrush(if selected {
                palette.selection_bg
            } else {
                palette.surface
            });
            let _ = FillRect(dis.hDC, &dis.rcItem, bg);
            let _ = DeleteObject(bg.into());
            // Cover box at left, vertically centered.
            let box_x = dis.rcItem.left + 4;
            let box_y = dis.rcItem.top + (ROW_H - 32) / 2;
            let bmp = thumb_url.as_ref().and_then(|u| self.thumbs.get(u));
            match bmp {
                Some(bmp) => {
                    let mem = CreateCompatibleDC(Some(dis.hDC));
                    let old = SelectObject(mem, (*bmp).into());
                    let _ = BitBlt(dis.hDC, box_x, box_y, 32, 32, Some(mem), 0, 0, SRCCOPY);
                    let _ = SelectObject(mem, old);
                    let _ = DeleteDC(mem);
                }
                None => {
                    let gray = CreateSolidBrush(palette.placeholder);
                    let r = RECT {
                        left: box_x,
                        top: box_y,
                        right: box_x + 32,
                        bottom: box_y + 32,
                    };
                    let _ = FillRect(dis.hDC, &r, gray);
                    let _ = DeleteObject(gray.into());
                }
            }
            let _ = SetBkMode(dis.hDC, TRANSPARENT);
            let _ = SetTextColor(
                dis.hDC,
                if selected {
                    palette.selection_text
                } else {
                    palette.text
                },
            );
            let mut text_rect = RECT {
                left: box_x + 40,
                top: dis.rcItem.top,
                right: dis.rcItem.right - 4,
                bottom: dis.rcItem.bottom,
            };
            let mut wide_text = wide(&text);
            let _ = DrawTextW(
                dis.hDC,
                &mut wide_text,
                &mut text_rect,
                DT_LEFT | DT_SINGLELINE | DT_VCENTER | DT_END_ELLIPSIS,
            );
            if dis.itemState.0 & ODS_FOCUS.0 != 0 {
                let _ = DrawFocusRect(dis.hDC, &dis.rcItem);
            }
        }
        match thumb_url {
            Some(url)
                if !self.thumbs.contains_key(&url)
                    && !self.thumb_pending.contains(&url)
                    && !self.thumb_failed.contains(&url) =>
            {
                Some(url)
            }
            _ => None,
        }
    }

    fn layout(&self) {
        unsafe {
            let mut rect = RECT::default();
            let _ = GetClientRect(self.hwnd, &mut rect);
            let w = rect.right;
            let h = rect.bottom;
            let mv = |hwnd: HWND, x: i32, y: i32, wd: i32, ht: i32| {
                let _ = MoveWindow(hwnd, x, y, wd.max(10), ht, true);
            };
            mv(self.search_edit, 12, 12, w - 420, 26);
            mv(GetDlgItem(Some(self.hwnd), ID_SEARCH_BTN).unwrap_or_default(), w - 400, 12, 70, 26);
            mv(GetDlgItem(Some(self.hwnd), ID_PLAYLISTS_BTN).unwrap_or_default(), w - 322, 12, 110, 26);
            mv(GetDlgItem(Some(self.hwnd), ID_LOGIN_BTN).unwrap_or_default(), w - 204, 12, 92, 26);
            mv(GetDlgItem(Some(self.hwnd), ID_SETTING_BTN).unwrap_or_default(), w - 104, 12, 92, 26);
            mv(self.account_label, 12, 44, w - 130, 20);
            mv(GetDlgItem(Some(self.hwnd), ID_LOGOUT_BTN).unwrap_or_default(), w - 104, 40, 92, 24);
            mv(self.list, 12, 70, w - 24, h - 368);
            // Now-playing, Apple Music shape, plain controls: square
            // cover left, title/artist right, transport underneath.
            let ny = h - 290;
            mv(self.art_label, 12, ny, 120, 120);
            mv(self.title_label, 144, ny + 6, w - 156, 30);
            mv(self.artist_label, 144, ny + 40, w - 156, 22);
            mv(GetDlgItem(Some(self.hwnd), ID_PREV).unwrap_or_default(), 144, ny + 72, 60, 28);
            mv(self.play_btn, 212, ny + 72, 90, 28);
            mv(GetDlgItem(Some(self.hwnd), ID_NEXT).unwrap_or_default(), 310, ny + 72, 60, 28);
            mv(GetDlgItem(Some(self.hwnd), ID_OPEN_BTN).unwrap_or_default(), 378, ny + 72, 110, 28);
            mv(self.shuffle_btn, 496, ny + 72, 110, 28);
            mv(self.repeat_btn, 614, ny + 72, 114, 28);
            mv(self.seek, 144, ny + 112, w - 316, 28);
            mv(self.time_label, w - 160, ny + 116, 148, 20);
            mv(self.volume, 144, ny + 148, 140, 28);
            mv(self.status_label, 296, ny + 152, w - 308, 40);
            mv(GetDlgItem(Some(self.hwnd), ID_NOW).unwrap_or_default(), 12, ny + 196, w - 24, 20);
        }
    }
}

unsafe extern "system" fn edit_subclass(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    _id: usize,
    _data: usize,
) -> LRESULT {
    if msg == WM_KEYDOWN && wparam.0 == VK_RETURN.0 as usize {
        if let Ok(parent) = GetParent(hwnd) {
            let _ = PostMessageW(
                Some(parent),
                WM_COMMAND,
                WPARAM(ID_SEARCH_BTN as usize),
                LPARAM(0),
            );
        }
        return LRESULT(0);
    }
    DefSubclassProc(hwnd, msg, wparam, lparam)
}

/// Trackbar click/drag handling: a click anywhere on the track lands
/// exactly under the cursor. The stock trackbar instead page-steps a
/// fixed amount toward the click, which feels like the thumb misses
/// the cursor. Position is mapped from the real channel rect
/// (TBM_GETCHANNELRECT) minus the thumb width (TBM_GETTHUMBRECT), so
/// left end = 0, right end = max, middle = half.
/// Subclass data: low 16 bits = max value, bit 16 set = volume slider
/// (apply live); clear = seek slider (label follows drag, seek on
/// release, timer does not fight the thumb via App::seeking).
unsafe extern "system" fn slider_subclass(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    _id: usize,
    data: usize,
) -> LRESULT {
    let dragging = GetCapture() == hwnd;
    let is_down = msg == WM_LBUTTONDOWN;
    let is_move = msg == WM_MOUSEMOVE && dragging && (wparam.0 & 0x0001) != 0;
    let is_up = msg == WM_LBUTTONUP && dragging;
    if !is_down && !is_move && !is_up {
        return DefSubclassProc(hwnd, msg, wparam, lparam);
    }
    let max = (data & 0xffff) as i32;
    let is_volume = (data >> 16) & 1 == 1;
    let x = (lparam.0 & 0xffff) as i16 as i32;
    let mut channel = RECT::default();
    let _ = send_msg(
        hwnd,
        TBM_GETCHANNELRECT,
        WPARAM(0),
        LPARAM(&mut channel as *mut RECT as isize),
    );
    let mut thumb = RECT::default();
    let _ = send_msg(
        hwnd,
        TBM_GETTHUMBRECT,
        WPARAM(0),
        LPARAM(&mut thumb as *mut RECT as isize),
    );
    let thumb_w = (thumb.right - thumb.left).max(0);
    let value = crate::slider::value_from_x(x, channel.left, channel.right, thumb_w, max);
    let _ = send_msg(hwnd, TBM_SETPOS, WPARAM(1), LPARAM(value as isize));
    if is_down {
        let _ = SetFocus(Some(hwnd));
        SetCapture(hwnd);
    }
    APP.with(|a| {
        let Ok(mut guard) = a.try_borrow_mut() else { return };
        let Some(app) = guard.as_mut() else { return };
        if is_volume {
            if let Some(p) = &app.player {
                p.set_volume(value as f64 / max as f64);
            }
        } else {
            app.seeking = !is_up;
            if let Some(p) = &app.player {
                let dur = p.duration();
                if dur > 0.0 {
                    let target = dur * value as f64 / max as f64;
                    set_text(
                        app.time_label,
                        &format!("{} / {}", fmt_time(target), fmt_time(dur)),
                    );
                    if is_up {
                        p.seek(target);
                        app.discord_presence(!p.is_paused(), Some(target));
                    }
                }
            }
        }
    });
    if is_up {
        let _ = ReleaseCapture();
    }
    LRESULT(0)
}

unsafe extern "system" fn wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_CREATE => {
            let settings = load_settings();
            theme::set_current(theme::resolve(settings.theme));
            let search_edit = make_control(
                hwnd,
                w!("EDIT"),
                "",
                WS_BORDER | WINDOW_STYLE(ES_AUTOHSCROLL as u32),
                12, 12, 420, 26, ID_SEARCH_EDIT,
            );
            let _ = SetWindowSubclass(search_edit, Some(edit_subclass), 1, 0);
            make_control(hwnd, w!("BUTTON"), "Search", WINDOW_STYLE(BS_PUSHBUTTON as u32), 440, 12, 70, 26, ID_SEARCH_BTN);
            make_control(hwnd, w!("BUTTON"), "My Playlists", WINDOW_STYLE(BS_PUSHBUTTON as u32), 518, 12, 110, 26, ID_PLAYLISTS_BTN);
            make_control(hwnd, w!("BUTTON"), "QR Login", WINDOW_STYLE(BS_PUSHBUTTON as u32), 636, 12, 92, 26, ID_LOGIN_BTN);
            make_control(hwnd, w!("BUTTON"), "Settings", WINDOW_STYLE(BS_PUSHBUTTON as u32), 636, 12, 92, 26, ID_SETTING_BTN);
            let account_label = make_control(hwnd, w!("STATIC"), "", WINDOW_STYLE::default(), 12, 44, 600, 20, ID_ACCOUNT);
            make_control(hwnd, w!("BUTTON"), "Logout", WINDOW_STYLE(BS_PUSHBUTTON as u32), 636, 40, 92, 24, ID_LOGOUT_BTN);
            let list = make_control(
                hwnd,
                w!("LISTBOX"),
                "",
                WS_BORDER
                    | WS_VSCROLL
                    | WINDOW_STYLE(
                        (LBS_NOTIFY | LBS_NOINTEGRALHEIGHT | LBS_OWNERDRAWFIXED | LBS_HASSTRINGS)
                            as u32,
                    ),
                12, 70, 716, 320, ID_LIST,
            );
            let _ = send_msg(list, LB_SETITEMHEIGHT, WPARAM(0), LPARAM(ROW_H as isize));
            let art_label = make_control(
                hwnd,
                w!("STATIC"),
                "",
                WINDOW_STYLE((SS_BITMAP | SS_CENTERIMAGE) as u32) | WS_BORDER,
                12, 398, 120, 120, ID_ART,
            );
            let title_label = make_control(hwnd, w!("STATIC"), "No song yet.", WINDOW_STYLE::default(), 144, 404, 560, 30, ID_TITLE);
            // Title a bit larger/bold, still a plain static label.
            unsafe {
                let face = wide("Segoe UI");
                let font = CreateFontW(
                    -20,
                    0,
                    0,
                    0,
                    600,
                    0,
                    0,
                    0,
                    windows::Win32::Graphics::Gdi::FONT_CHARSET(0),
                    windows::Win32::Graphics::Gdi::FONT_OUTPUT_PRECISION(0),
                    windows::Win32::Graphics::Gdi::FONT_CLIP_PRECISION(0),
                    windows::Win32::Graphics::Gdi::FONT_QUALITY(0),
                    0,
                    PCWSTR(face.as_ptr()),
                );
                if !font.is_invalid() {
                    let _ = send_msg(title_label, WM_SETFONT, WPARAM(font.0 as usize), LPARAM(1));
                }
            }
            let artist_label = make_control(hwnd, w!("STATIC"), "", WINDOW_STYLE::default(), 144, 438, 560, 22, ID_ARTIST);
            make_control(hwnd, w!("STATIC"), "", WINDOW_STYLE::default(), 12, 594, 716, 20, ID_NOW);
            make_control(hwnd, w!("BUTTON"), "<<", WINDOW_STYLE(BS_PUSHBUTTON as u32), 144, 470, 60, 28, ID_PREV);
            let play_btn = make_control(hwnd, w!("BUTTON"), "Play", WINDOW_STYLE(BS_PUSHBUTTON as u32), 212, 470, 90, 28, ID_PLAY);
            make_control(hwnd, w!("BUTTON"), ">>", WINDOW_STYLE(BS_PUSHBUTTON as u32), 310, 470, 60, 28, ID_NEXT);
            make_control(hwnd, w!("BUTTON"), "Open / Play", WINDOW_STYLE(BS_PUSHBUTTON as u32), 378, 470, 110, 28, ID_OPEN_BTN);
            let shuffle_btn = make_control(hwnd, w!("BUTTON"), if settings.shuffle { "Shuffle: On" } else { "Shuffle: Off" }, WINDOW_STYLE(BS_PUSHBUTTON as u32), 496, 470, 110, 28, ID_SHUFFLE_BTN);
            let repeat_btn = make_control(hwnd, w!("BUTTON"), &format!("Repeat: {}", settings.repeat.label()), WINDOW_STYLE(BS_PUSHBUTTON as u32), 614, 470, 114, 28, ID_REPEAT_BTN);
            let seek = make_control(hwnd, w!("msctls_trackbar32"), "", WINDOW_STYLE(TBS_HORZ as u32), 144, 510, 440, 28, ID_SEEK);
            let _ = send_msg(seek, TBM_SETRANGE, WPARAM(1), LPARAM((1000 << 16) as isize));
            // Click lands under the cursor (no stock page-step).
            let _ = SetWindowSubclass(seek, Some(slider_subclass), 2, 1000);
            let time_label = make_control(hwnd, w!("STATIC"), "0:00 / 0:00", WINDOW_STYLE::default(), 596, 514, 132, 20, ID_TIME);
            let volume = make_control(hwnd, w!("msctls_trackbar32"), "", WINDOW_STYLE(TBS_HORZ as u32), 144, 546, 180, 28, ID_VOLUME);
            let _ = send_msg(volume, TBM_SETRANGE, WPARAM(1), LPARAM((100 << 16) as isize));
            let _ = send_msg(volume, TBM_SETPOS, WPARAM(1), LPARAM(80));
            let _ = SetWindowSubclass(volume, Some(slider_subclass), 3, 100 | (1 << 16));
            let status_label = make_control(hwnd, w!("STATIC"), "Ready.", WINDOW_STYLE::default(), 296, 550, 392, 40, ID_STATUS);

            log::log("wm_create: controls created");
            let session = dpapi::load();
            log::log(if session.is_some() {
                "wm_create: session loaded"
            } else {
                "wm_create: no session"
            });
            let player = match Player::new(hwnd) {
                Ok(p) => {
                    log::log("wm_create: player created");
                    Some(p)
                }
                Err(e) => {
                    log::log(&format!("wm_create: player failed: {e}"));
                    set_text(status_label, &format!("Media Foundation failed: {e}"));
                    None
                }
            };
            let smtc = Smtc::new(hwnd);
            let app = App {
                hwnd,
                search_edit,
                list,
                art_label,
                title_label,
                artist_label,
                play_btn,
                shuffle_btn,
                repeat_btn,
                seek,
                time_label,
                volume,
                account_label,
                status_label,
                items: Vec::new(),
                queue: Vec::new(),
                queue_index: 0,
                session,
                player,
                play_gen: 0,
                play_gen_shared: Arc::new(AtomicU64::new(0)),
                settings,
                dark: theme::is_dark(),
                ram_cache: Arc::new(Mutex::new(RamCache::new(settings.cache_limit.bytes()))),
                cache_epoch: Arc::new(AtomicU64::new(0)),
                cache_tx: spawn_cache_worker(),
                current_stem: Arc::new(Mutex::new(None)),
                current_cache_path: None,
                seeking: false,
                art_bmp: None,
                art_gen: 0,
                thumbs: HashMap::new(),
                thumb_order: VecDeque::new(),
                thumb_pending: HashSet::new(),
                thumb_failed: HashSet::new(),
                prefetched: None,
                prefetch_in_flight: None,
                prefetch_scheduled_gen: 0,
                downloading: HashSet::new(),
                attempts: crate::route::Attempts::new(),
                source_kind: None,
                awaiting_stem: None,
                smtc,
                discord: DiscordRpc::new(settings.discord_rpc),
                last_media_action: None,
            };
            app.refresh_account();
            // Extract embedded yt-dlp once in the background (or pick
            // up a manual yt-dlp.exe beside the exe) so the first
            // play does not wait for it.
            std::thread::spawn(|| match net::ensure_ytdlp() {
                Ok(path) => log::log(&format!("yt-dlp ready: {}", path.display())),
                Err(e) => log::log(&format!("yt-dlp extract failed: {e}")),
            });
            theme::apply_window(hwnd);
            theme::set_window_icon(hwnd);
            APP.with(|a| *a.borrow_mut() = Some(app));
            let _ = SetTimer(Some(hwnd), TIMER_ID, 500, None);
            log::log("wm_create: done");
            LRESULT(0)
        }
        WM_SIZE => {
            APP.with(|a| {
                if let Ok(guard) = a.try_borrow() {
                    if let Some(app) = guard.as_ref() {
                        app.layout();
                    }
                }
            });
            // MoveWindow(repaint) inside layout can ask the owner-draw
            // list to redraw while APP was borrowed; the draw handler
            // skips then, so request a fresh paint now that the borrow
            // is released.
            let _ = InvalidateRect(GetDlgItem(Some(hwnd), ID_LIST).ok(), None, false);
            LRESULT(0)
        }
        WM_TIMER => {
            APP.with(|a| {
                if let Ok(mut guard) = a.try_borrow_mut() {
                    if let Some(app) = guard.as_mut() {
                        app.on_timer();
                    }
                }
            });
            LRESULT(0)
        }
        WM_COMMAND => {
            let id = (wparam.0 & 0xffff) as i32;
            let code = ((wparam.0 >> 16) & 0xffff) as u32;
            if id == ID_LOGIN_BTN {
                // Creates/shows a window: never while APP is borrowed.
                let choice = APP.with(|a| {
                    a.try_borrow()
                        .ok()
                        .and_then(|g| g.as_ref().map(|app| app.settings.theme))
                        .unwrap_or_default()
                });
                open_login_dialog(hwnd, choice);
                return LRESULT(0);
            }
            if id == ID_SETTING_BTN {
                // Modal dialog with its own message loop: snapshot the
                // settings in a short borrow, release it, then open.
                let settings = APP.with(|a| {
                    a.try_borrow()
                        .ok()
                        .and_then(|g| g.as_ref().map(|app| app.settings))
                        .unwrap_or_default()
                });
                open_settings_dialog(hwnd, settings);
                return LRESULT(0);
            }
            APP.with(|a| {
                let Ok(mut guard) = a.try_borrow_mut() else { return };
                let Some(app) = guard.as_mut() else { return };
                match id {
                    ID_SEARCH_BTN => app.do_search(),
                    ID_PLAYLISTS_BTN => app.show_library(),
                    ID_LOGOUT_BTN => {
                        app.session = None;
                        dpapi::clear();
                        app.refresh_account();
                        app.status("Logged out. Cookie removed from this laptop.");
                    }
                    ID_PLAY => app.toggle_play(),
                    ID_NEXT => app.play_next_manual(),
                    ID_SHUFFLE_BTN => app.toggle_shuffle(),
                    ID_REPEAT_BTN => app.cycle_repeat(),
                    ID_PREV => {
                        let prev = app.queue_index.saturating_sub(1);
                        app.play_queue_index(prev);
                    }
                    ID_OPEN_BTN => {
                        if let Some(idx) = app.selected_index() {
                            app.play_from_list(idx);
                        }
                    }
                    ID_LIST if code == LBN_DBLCLK => {
                        if let Some(idx) = app.selected_index() {
                            app.play_from_list(idx);
                        }
                    }
                    ID_LIST if code == LBN_SELCHANGE => {
                        // Preview cover/title only while nothing is queued,
                        // so it never fights the playing song.
                        if app.queue.is_empty() {
                            if let Some(idx) = app.selected_index() {
                                match app.items.get(idx).cloned() {
                                    Some(ListItem::Song(song)) => app.set_now(
                                        &song.title,
                                        &song.artist,
                                        song.thumbnail_url.as_deref(),
                                    ),
                                    Some(ListItem::Playlist(pl)) => app.set_now(
                                        &pl.title,
                                        &pl.subtitle,
                                        pl.thumbnail_url.as_deref(),
                                    ),
                                    None => {}
                                }
                            }
                        }
                    }
                    _ => {}
                }
            });
            LRESULT(0)
        }
        WM_HSCROLL => {
            let control = HWND(lparam.0 as *mut core::ffi::c_void);
            APP.with(|a| {
                let Ok(mut guard) = a.try_borrow_mut() else { return };
                let Some(app) = guard.as_mut() else { return };
                if control == app.volume {
                    let v = send_msg(app.volume, TBM_GETPOS, WPARAM(0), LPARAM(0)).0;
                    if let Some(p) = &app.player {
                        p.set_volume(v as f64 / 100.0);
                    }
                } else if control == app.seek {
                    let code = (wparam.0 & 0xffff) as u32;
                    // TB_THUMBTRACK=5, TB_ENDTRACK=8
                    if code == 5 {
                        app.seeking = true;
                    } else if code == 8 || code == 4 {
                        app.seeking = false;
                        let v = send_msg(app.seek, TBM_GETPOS, WPARAM(0), LPARAM(0)).0;
                        if let Some(p) = &app.player {
                            let dur = p.duration();
                            if dur > 0.0 {
                                let target = dur * v as f64 / 1000.0;
                                p.seek(target);
                                app.discord_presence(!p.is_paused(), Some(target));
                            }
                        }
                    }
                }
            });
            LRESULT(0)
        }
        WM_DRAWITEM => {
            let dis = &*(lparam.0 as *const DRAWITEMSTRUCT);
            if dis.CtlID as i32 == ID_LIST {
                APP.with(|a| {
                    // Never panic on reentry: if an outer handler still
                    // holds APP (synchronous draw during a list update),
                    // skip this row; that path invalidates the list so
                    // it repaints once the borrow is released.
                    if let Ok(mut guard) = a.try_borrow_mut() {
                        if let Some(app) = guard.as_mut() {
                            if let Some(url) = app.draw_item(dis) {
                                app.request_thumb(&url);
                            }
                        }
                    }
                });
                return LRESULT(1);
            }
            LRESULT(0)
        }
        WM_UI_MSG => {
            let msg = *Box::from_raw(lparam.0 as *mut UiMsg);
            let mut msg = Some(msg);
            APP.with(|a| {
                let Ok(mut guard) = a.try_borrow_mut() else {
                    // Reentered while an outer handler holds APP: queue
                    // the message again instead of panicking or dropping
                    // e.g. a playlist/thumbnail update.
                    if let Some(m) = msg.take() {
                        post(hwnd.0 as isize, m);
                    }
                    return;
                };
                let Some(app) = guard.as_mut() else { return };
                let msg = msg.take().unwrap();
                match msg {
                    UiMsg::Status(s) => app.status(&s),
                    UiMsg::Items { items, heading } => {
                        app.show_items(items, &heading);
                    }
                    UiMsg::StreamReady { gen, url, stem } => app.on_stream_ready(gen, url, stem),
                    UiMsg::LocalReady { gen, stem, source } => {
                        app.on_local_ready(gen, stem, source)
                    }
                    UiMsg::DirectFailed { gen, stem, message } => {
                        app.on_direct_failed(gen, stem, message)
                    }
                    UiMsg::ThumbReady { url, bytes } => app.on_thumb_ready(url, bytes),
                    UiMsg::ThumbFailed { url } => {
                        app.thumb_pending.remove(&url);
                        app.thumb_failed.insert(url);
                    }
                    UiMsg::ArtReady { gen, bytes } => {
                        if gen == app.art_gen {
                            let bmp = art::decode_to_hbitmap(&bytes, 120);
                            app.set_art_bitmap(bmp);
                        }
                    }
                    UiMsg::PrefetchTick { gen } => app.on_prefetch_tick(gen),
                    UiMsg::PrefetchReady { gen, stem } => app.on_prefetch_ready(gen, stem),
                    UiMsg::PrefetchFailed { stem, message } => app.on_prefetch_failed(stem, message),
                    UiMsg::StreamError { gen, message } => {
                        if gen == app.play_gen {
                            app.status(&message);
                            set_text(app.play_btn, "Play");
                            app.smtc_status(PlaybackState::Stopped);
                            app.discord_clear();
                        }
                    }
                }
            });
            LRESULT(0)
        }
        WM_LOGIN_DONE => {
            let mut session = Some(*Box::from_raw(lparam.0 as *mut Session));
            APP.with(|a| {
                let Ok(mut guard) = a.try_borrow_mut() else {
                    if let Some(s) = session.take() {
                        let _ = PostMessageW(
                            Some(hwnd),
                            WM_LOGIN_DONE,
                            WPARAM(0),
                            LPARAM(Box::into_raw(Box::new(s)) as isize),
                        );
                    }
                    return;
                };
                let Some(app) = guard.as_mut() else { return };
                let session = session.take().unwrap();
                match dpapi::save(&session) {
                    Ok(()) => app.status("Login successful. Cookie stored encrypted (DPAPI)."),
                    Err(e) => app.status(&format!("Login received but saving failed: {e}")),
                }
                app.session = Some(session);
                app.refresh_account();
            });
            LRESULT(0)
        }
        WM_PLAYER_ENDED => {
            APP.with(|a| {
                let Ok(mut guard) = a.try_borrow_mut() else {
                    let _ = PostMessageW(Some(hwnd), WM_PLAYER_ENDED, WPARAM(0), LPARAM(0));
                    return;
                };
                let Some(app) = guard.as_mut() else { return };
                // Shuffle/repeat decide; play_queue_index past the
                // end shows "Queue finished." and clears presence.
                app.play_next_auto();
            });
            LRESULT(0)
        }
        WM_PLAYER_ERROR => {
            // wparam = MF_MEDIA_ENGINE_ERR code, lparam = HRESULT.
            log::log(&format!(
                "media foundation error: code={} hresult={:#010x}",
                wparam.0, lparam.0 as u32
            ));
            APP.with(|a| {
                let Ok(mut guard) = a.try_borrow_mut() else {
                    let _ = PostMessageW(Some(hwnd), WM_PLAYER_ERROR, wparam, lparam);
                    return;
                };
                let Some(app) = guard.as_mut() else { return };
                app.on_player_error();
            });
            LRESULT(0)
        }
        WM_SETTINGS_CHANGED => {
            let mut settings = Some(*Box::from_raw(lparam.0 as *mut Settings));
            APP.with(|a| {
                let Ok(mut guard) = a.try_borrow_mut() else {
                    if let Some(s) = settings.take() {
                        let _ = PostMessageW(
                            Some(hwnd),
                            WM_SETTINGS_CHANGED,
                            WPARAM(0),
                            LPARAM(Box::into_raw(Box::new(s)) as isize),
                        );
                    }
                    return;
                };
                let Some(app) = guard.as_mut() else { return };
                if let Some(s) = settings.take() {
                    app.apply_settings(s);
                }
            });
            LRESULT(0)
        }
        WM_CLEAR_CACHE => {
            let dialog = HWND(wparam.0 as *mut core::ffi::c_void);
            let mut result: Option<String> = None;
            APP.with(|a| {
                if let Ok(mut guard) = a.try_borrow_mut() {
                    if let Some(app) = guard.as_mut() {
                        result = Some(app.clear_cache());
                    }
                }
            });
            match result {
                Some(text) => {
                    APP.with(|a| {
                        if let Ok(guard) = a.try_borrow() {
                            if let Some(app) = guard.as_ref() {
                                app.status(&text);
                            }
                        }
                    });
                    post_clear_result(dialog, text);
                }
                None => {
                    // Reentered: retry shortly via re-post.
                    let _ = PostMessageW(Some(hwnd), WM_CLEAR_CACHE, wparam, LPARAM(0));
                }
            }
            LRESULT(0)
        }
        WM_SMTC_BUTTON => {
            // Posted from the WinRT ButtonPressed handler thread.
            if let Some(action) = MediaAction::from_smtc_button(wparam.0 as i32) {
                APP.with(|a| {
                    let Ok(mut guard) = a.try_borrow_mut() else {
                        let _ = PostMessageW(Some(hwnd), WM_SMTC_BUTTON, wparam, LPARAM(0));
                        return;
                    };
                    if let Some(app) = guard.as_mut() {
                        app.media_action(action);
                    }
                });
            }
            LRESULT(0)
        }
        WM_APPCOMMAND => {
            // Keyboard media keys (complement to SMTC; deduped in
            // media_action if both routes deliver one press).
            let code = crate::smtc::appcommand_from_lparam(lparam.0);
            if let Some(action) = MediaAction::from_appcommand(code) {
                APP.with(|a| {
                    if let Ok(mut guard) = a.try_borrow_mut() {
                        if let Some(app) = guard.as_mut() {
                            app.media_action(action);
                        }
                    }
                });
                return LRESULT(1);
            }
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_ERASEBKGND => theme::erase_background(hwnd, wparam),
        WM_CTLCOLORSTATIC | WM_CTLCOLOREDIT | WM_CTLCOLORLISTBOX | WM_CTLCOLORBTN => {
            theme::ctl_color(wparam, lparam)
        }
        WM_SETTINGCHANGE => {
            // Windows theme may have flipped; re-resolve outside
            // any borrow via a posted refresh (Device mode only
            // actually changes anything).
            let _ = PostMessageW(Some(hwnd), WM_THEME_REFRESH, WPARAM(0), LPARAM(0));
            LRESULT(0)
        }
        WM_THEME_REFRESH => {
            APP.with(|a| {
                let Ok(mut guard) = a.try_borrow_mut() else {
                    let _ = PostMessageW(Some(hwnd), WM_THEME_REFRESH, WPARAM(0), LPARAM(0));
                    return;
                };
                let Some(app) = guard.as_mut() else { return };
                if app.settings.theme == crate::theme::Theme::Device {
                    let dark = theme::resolve(crate::theme::Theme::Device);
                    if dark != app.dark {
                        app.dark = dark;
                        theme::set_current(dark);
                        theme::apply_and_invalidate(app.hwnd);
                    }
                }
            });
            LRESULT(0)
        }
        WM_DESTROY => {
            APP.with(|a| {
                if let Ok(mut guard) = a.try_borrow_mut() {
                    if let Some(app) = guard.as_mut() {
                        // Clear the Discord presence before exit.
                        app.discord.shutdown();
                        app.set_art_bitmap(None);
                        for (_, bmp) in app.thumbs.drain() {
                            let _ = DeleteObject(bmp.into());
                        }
                    }
                }
            });
            let _ = KillTimer(Some(hwnd), TIMER_ID);
            PostQuitMessage(0);
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

/// Space = play/pause, Left/Right = previous/next, without
/// stealing keys from the search edit (typing), buttons (Space
/// clicks the focused button), or sliders (arrows adjust them).
/// Returns true when the key was consumed.
unsafe fn handle_transport_key(msg: &MSG) -> bool {
    if msg.message != WM_KEYDOWN {
        return false;
    }
    let key = msg.wParam.0;
    if key != VK_SPACE.0 as usize && key != VK_LEFT.0 as usize && key != VK_RIGHT.0 as usize {
        return false;
    }
    let focus = GetFocus();
    let mut consumed = false;
    APP.with(|a| {
        let Ok(mut guard) = a.try_borrow_mut() else { return };
        let Some(app) = guard.as_mut() else { return };
        if focus == app.search_edit {
            return;
        }
        if key == VK_SPACE.0 as usize {
            // A focused button keeps its native Space-click.
            let mut class = [0u16; 32];
            let n = GetClassNameW(focus, &mut class);
            if n > 0 && String::from_utf16_lossy(&class[..n as usize]) == "Button" {
                return;
            }
            app.toggle_play();
            consumed = true;
        } else {
            if focus == app.seek || focus == app.volume {
                return;
            }
            if key == VK_RIGHT.0 as usize {
                app.play_next_manual();
            } else {
                let prev = app.queue_index.saturating_sub(1);
                app.play_queue_index(prev);
            }
            consumed = true;
        }
    });
    consumed
}

pub fn run() {
    unsafe {
        theme::init_dark_mode_support();
        let hr = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        log::log(&format!("run: CoInitializeEx hr={:#010x}", hr.0 as u32));
        let icc = INITCOMMONCONTROLSEX {
            dwSize: std::mem::size_of::<INITCOMMONCONTROLSEX>() as u32,
            dwICC: ICC_BAR_CLASSES,
        };
        let _ = InitCommonControlsEx(&icc);
        let hinstance = GetModuleHandleW(None).unwrap_or_default();
        let class = w!("lightMusicMain");
        let wc = WNDCLASSW {
            lpfnWndProc: Some(wndproc),
            hInstance: hinstance.into(),
            lpszClassName: class,
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
            hIcon: theme::app_icon(32),
            ..Default::default()
        };
        let atom = RegisterClassW(&wc);
        log::log(&format!("run: RegisterClassW atom={atom}"));
        let title = wide("lightMusic");
        let hwnd = CreateWindowExW(
            WINDOW_EX_STYLE::default(),
            class,
            PCWSTR(title.as_ptr()),
            WS_OVERLAPPEDWINDOW,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            760,
            700,
            None,
            None,
            Some(hinstance.into()),
            None,
        );
        match hwnd {
            Ok(hwnd) => {
                log::log("run: window created");
                let _ = ShowWindow(hwnd, SW_SHOW);
                let _ = UpdateWindow(hwnd);
                log::log("run: message loop");
                let mut msg = MSG::default();
                while GetMessageW(&mut msg, None, 0, 0).as_bool() {
                    if !handle_transport_key(&msg) {
                        let _ = TranslateMessage(&msg);
                        DispatchMessageW(&msg);
                    }
                }
            }
            Err(e) => {
                log::log(&format!("run: CreateWindowExW failed: {e}"));
                log::message_box(
                    "lightMusic error",
                    &format!(
                        "Main window failed to create.\n\n{e}\n\nDetails are in %APPDATA%\\lightMusic\\startup.log"
                    ),
                );
            }
        }
    }
}
