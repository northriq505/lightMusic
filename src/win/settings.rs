//! Plain modal Settings dialog: Quality, Cache limit (the cache
//! is always Storage), Theme (Light/Dark/Device), Discord Rich
//! Presence toggle, Clear cache, Close. Shuffle/Repeat live on
//! the main window transport row, not here.
//! All settings live here, not
//! on the main window (Ariq's request).
//!
//! Reentrancy care (the RefCell crash lesson): the dialog keeps its
//! own thread-local state, never touches the main window's APP
//! RefCell, and is opened without that borrow held. Changes are
//! posted to the main window, which applies + persists them; the
//! clear-cache result is posted back here for display. The parent is
//! disabled while the dialog runs its own message loop (modal), so
//! main-window messages (timer, player ended, UI updates) still flow.

use crate::cache::{CacheLimit, Settings};
use crate::quality::Quality;
use crate::theme::Theme;
use super::theme;
use std::cell::RefCell;
use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::Graphics::Gdi::{GetStockObject, DEFAULT_GUI_FONT, HFONT};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Input::KeyboardAndMouse::EnableWindow;
use windows::Win32::UI::WindowsAndMessaging::*;

pub const WM_SETTINGS_CHANGED: u32 = WM_APP + 40; // to main, Box<Settings>
pub const WM_CLEAR_CACHE: u32 = WM_APP + 41; // to main, wparam = dialog hwnd
const WM_CLEAR_RESULT: u32 = WM_APP + 42; // to dialog, Box<String>

const ID_QUALITY: i32 = 201;
const ID_CACHE_LIMIT: i32 = 203;
const ID_CLEAR: i32 = 204;
const ID_CLOSE: i32 = 205;
const ID_RESULT: i32 = 206;
const ID_THEME: i32 = 207;
const ID_DISCORD: i32 = 208;
const BS_AUTOCHECKBOX: u32 = 0x0003;
const BM_GETCHECK: u32 = 0x00F0;
const BM_SETCHECK: u32 = 0x00F1;
const BST_CHECKED: usize = 1;
const CBS_DROPDOWNLIST: u32 = 0x0003;
const CB_ADDSTRING: u32 = 0x0143;
const CB_SETCURSEL: u32 = 0x014E;
const CB_GETCURSEL: u32 = 0x0147;
const CBN_SELCHANGE: u32 = 1;

struct DialogState {
    parent: HWND,
    settings: Settings,
    result_label: HWND,
}

thread_local! {
    static DLG: RefCell<Option<DialogState>> = const { RefCell::new(None) };
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

unsafe fn send_msg(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    SendMessageW(hwnd, msg, Some(w), Some(l))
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

unsafe fn combo(parent: HWND, x: i32, y: i32, id: i32, labels: &[&str], sel: usize) -> HWND {
    let hwnd = make_control(
        parent,
        w!("COMBOBOX"),
        "",
        WINDOW_STYLE(CBS_DROPDOWNLIST) | WS_VSCROLL,
        x,
        y,
        150,
        140,
        id,
    );
    for label in labels {
        let wl = wide(label);
        let _ = send_msg(hwnd, CB_ADDSTRING, WPARAM(0), LPARAM(wl.as_ptr() as isize));
    }
    let _ = send_msg(hwnd, CB_SETCURSEL, WPARAM(sel), LPARAM(0));
    hwnd
}

fn post_settings(parent: HWND, settings: Settings) {
    unsafe {
        let _ = PostMessageW(
            Some(parent),
            WM_SETTINGS_CHANGED,
            WPARAM(0),
            LPARAM(Box::into_raw(Box::new(settings)) as isize),
        );
    }
}

unsafe extern "system" fn dlg_wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_COMMAND => {
            let id = (wparam.0 & 0xffff) as i32;
            let code = ((wparam.0 >> 16) & 0xffff) as u32;
            match id {
                ID_CLOSE => {
                    let _ = DestroyWindow(hwnd);
                }
                ID_DISCORD => {
                    let checked = send_msg(
                        GetDlgItem(Some(hwnd), ID_DISCORD).unwrap_or_default(),
                        BM_GETCHECK,
                        WPARAM(0),
                        LPARAM(0),
                    )
                    .0 == BST_CHECKED as isize;
                    let mut changed: Option<(HWND, Settings)> = None;
                    DLG.with(|d| {
                        if let Ok(mut guard) = d.try_borrow_mut() {
                            if let Some(state) = guard.as_mut() {
                                state.settings.discord_rpc = checked;
                                changed = Some((state.parent, state.settings));
                            }
                        }
                    });
                    if let Some((parent, settings)) = changed {
                        post_settings(parent, settings);
                    }
                }
                ID_CLEAR => {
                    DLG.with(|d| {
                        if let Ok(guard) = d.try_borrow() {
                            if let Some(state) = guard.as_ref() {
                                let _ = PostMessageW(
                                    Some(state.parent),
                                    WM_CLEAR_CACHE,
                                    WPARAM(hwnd.0 as usize),
                                    LPARAM(0),
                                );
                                let t = wide("Clearing cache...");
                                let _ = SetWindowTextW(state.result_label, PCWSTR(t.as_ptr()));
                            }
                        }
                    });
                }
                ID_QUALITY | ID_CACHE_LIMIT | ID_THEME
                    if code == CBN_SELCHANGE =>
                {
                    let sel = send_msg(
                        GetDlgItem(Some(hwnd), id).unwrap_or_default(),
                        CB_GETCURSEL,
                        WPARAM(0),
                        LPARAM(0),
                    )
                    .0;
                    if sel >= 0 {
                        // Mutate in a short borrow; apply/post after
                        // it is released (theme apply invalidates,
                        // which must never paint into a held borrow).
                        let mut changed: Option<(HWND, Settings)> = None;
                        DLG.with(|d| {
                            if let Ok(mut guard) = d.try_borrow_mut() {
                                if let Some(state) = guard.as_mut() {
                                    match id {
                                        ID_QUALITY => {
                                            state.settings.quality =
                                                Quality::from_index(sel as usize)
                                        }
                                        ID_THEME => {
                                            state.settings.theme =
                                                Theme::from_index(sel as usize)
                                        }
                                        _ => {
                                            state.settings.cache_limit =
                                                CacheLimit::from_index(sel as usize)
                                        }
                                    }
                                    changed = Some((state.parent, state.settings));
                                }
                            }
                        });
                        if let Some((parent, settings)) = changed {
                            if id == ID_THEME {
                                // This dialog repaints itself right
                                // away; the main window applies +
                                // persists on WM_SETTINGS_CHANGED.
                                theme::set_current(theme::resolve(settings.theme));
                                theme::apply_and_invalidate(hwnd);
                            }
                            post_settings(parent, settings);
                        }
                    }
                }
                _ => {}
            }
            LRESULT(0)
        }
        WM_CLEAR_RESULT => {
            let text = *Box::from_raw(lparam.0 as *mut String);
            DLG.with(|d| {
                if let Ok(guard) = d.try_borrow() {
                    if let Some(state) = guard.as_ref() {
                        let t = wide(&text);
                        let _ = SetWindowTextW(state.result_label, PCWSTR(t.as_ptr()));
                    }
                }
            });
            LRESULT(0)
        }
        WM_ERASEBKGND => theme::erase_background(hwnd, wparam),
        WM_CTLCOLORSTATIC | WM_CTLCOLOREDIT | WM_CTLCOLORLISTBOX | WM_CTLCOLORBTN => {
            theme::ctl_color(wparam, lparam)
        }
        WM_SETTINGCHANGE => {
            // Windows theme flipped: follow it in Device mode.
            let choice = DLG.with(|d| {
                d.try_borrow()
                    .ok()
                    .and_then(|g| g.as_ref().map(|state| state.settings.theme))
            });
            if choice == Some(Theme::Device) {
                theme::set_current(theme::resolve(Theme::Device));
                theme::apply_and_invalidate(hwnd);
            }
            LRESULT(0)
        }
        WM_CLOSE => {
            let _ = DestroyWindow(hwnd);
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

/// Open the modal Setting dialog. Caller must NOT hold the main APP
/// borrow: this runs a nested message loop until Close.
pub fn open_settings_dialog(parent: HWND, settings: Settings) {
    unsafe {
        let hinstance = GetModuleHandleW(None).unwrap_or_default();
        let class = w!("lightMusicSetting");
        let wc = WNDCLASSW {
            lpfnWndProc: Some(dlg_wndproc),
            hInstance: hinstance.into(),
            lpszClassName: class,
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
            hIcon: theme::app_icon(32),
            ..Default::default()
        };
        RegisterClassW(&wc);
        let title = wide("Settings — lightMusic");
        let hwnd = CreateWindowExW(
            WINDOW_EX_STYLE::default(),
            class,
            PCWSTR(title.as_ptr()),
            WS_OVERLAPPED | WS_CAPTION | WS_SYSMENU,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            360,
            332,
            Some(parent),
            None,
            Some(hinstance.into()),
            None,
        );
        let Ok(hwnd) = hwnd else { return };

        make_control(hwnd, w!("STATIC"), "Quality:", WINDOW_STYLE::default(), 16, 20, 110, 20, 210);
        combo(hwnd, 136, 16, ID_QUALITY, &["Low", "Medium", "High"], settings.quality.index());
        make_control(hwnd, w!("STATIC"), "Cache limit:", WINDOW_STYLE::default(), 16, 56, 110, 20, 212);
        combo(
            hwnd,
            136,
            52,
            ID_CACHE_LIMIT,
            &["500 MB", "1 GB", "2 GB", "5 GB"],
            settings.cache_limit.index(),
        );
        make_control(hwnd, w!("STATIC"), "Theme:", WINDOW_STYLE::default(), 16, 92, 110, 20, 213);
        combo(
            hwnd,
            136,
            88,
            ID_THEME,
            &["Light", "Dark", "Device"],
            settings.theme.index(),
        );
        let discord_check = make_control(
            hwnd,
            w!("BUTTON"),
            "Discord Rich Presence",
            WINDOW_STYLE(BS_AUTOCHECKBOX),
            16,
            126,
            220,
            22,
            ID_DISCORD,
        );
        if settings.discord_rpc {
            let _ = send_msg(discord_check, BM_SETCHECK, WPARAM(BST_CHECKED), LPARAM(0));
        }
        make_control(
            hwnd,
            w!("BUTTON"),
            "Clear cache",
            WINDOW_STYLE(BS_PUSHBUTTON as u32),
            16,
            160,
            150,
            28,
            ID_CLEAR,
        );
        let result_label = make_control(hwnd, w!("STATIC"), "", WINDOW_STYLE::default(), 16, 196, 320, 40, ID_RESULT);
        make_control(
            hwnd,
            w!("BUTTON"),
            "Close",
            WINDOW_STYLE(BS_PUSHBUTTON as u32),
            236,
            244,
            100,
            28,
            ID_CLOSE,
        );
        theme::apply_window(hwnd);
        theme::set_window_icon(hwnd);

        DLG.with(|d| {
            *d.borrow_mut() = Some(DialogState {
                parent,
                settings,
                result_label,
            })
        });
        let _ = ShowWindow(hwnd, SW_SHOW);
        let _ = EnableWindow(parent, false);
        let mut msg = MSG::default();
        while IsWindow(Some(hwnd)).as_bool() && GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
        DLG.with(|d| *d.borrow_mut() = None);
        let _ = EnableWindow(parent, true);
        let _ = SetForegroundWindow(parent);
    }
}

/// Post the clear-cache result text back to the dialog.
pub fn post_clear_result(dialog: HWND, text: String) {
    unsafe {
        let _ = PostMessageW(
            Some(dialog),
            WM_CLEAR_RESULT,
            WPARAM(0),
            LPARAM(Box::into_raw(Box::new(text)) as isize),
        );
    }
}
