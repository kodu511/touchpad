//! The tray icon and its menu. They run on their own thread, because an open
//! menu holds up every message on its thread.

use std::cell::RefCell;
use std::env;
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;

use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::UI::Shell::{
    NIF_ICON, NIF_INFO, NIF_MESSAGE, NIF_TIP, NIIF_INFO, NIIF_WARNING, NIM_ADD, NIM_DELETE,
    NIM_MODIFY, NIN_BALLOONUSERCLICK, NOTIFY_ICON_MESSAGE, NOTIFYICONDATAW, Shell_NotifyIconW,
};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{HSTRING, PCWSTR, Result, w};

use crate::canvas::{Canvas, Rect};
use crate::update::{News, Status, Updater};
use crate::{settings, theme};

const ICON_ID: u32 = 1;
/// Mouse events on the icon.
const WM_ICON: u32 = WM_APP;
const WM_NOTIFY_USER: u32 = WM_APP + 1;
const WM_SETTINGS_CHANGED: u32 = WM_APP + 2;
const CLASS: PCWSTR = w!("TouchpadTray");

const SETTINGS: usize = 1;
const PAUSE: usize = 2;
const QUIT: usize = 3;
const UPDATE: usize = 4;

/// What the tray asks the app to do.
pub enum Request {
    Quit,
    ReloadSettings,
    /// An update replaced the `.exe`.
    Restart,
}

/// Called by the settings window, which is another process. Without this the
/// app would notice a change only at the next touch.
pub fn settings_changed() {
    unsafe {
        if let Ok(window) = FindWindowW(CLASS, None) {
            let _ = PostMessageW(Some(window), WM_SETTINGS_CHANGED, WPARAM(0), LPARAM(0));
        }
    }
}

struct Shared {
    paused: AtomicBool,
    /// The notification to show next, or the one shown last.
    notice: Mutex<Notice>,
    check_for_updates: Arc<AtomicBool>,
}

#[derive(Default)]
struct Notice {
    text: String,
    kind: Kind,
}

#[derive(Default, Clone, Copy, PartialEq)]
enum Kind {
    #[default]
    Warning,
    Info,
    /// A click on the notification restarts the app to update it.
    Update,
}

impl Shared {
    fn show(&self, window: isize, text: &str, kind: Kind) {
        eprintln!("{text}");
        *self.notice.lock().unwrap() = Notice {
            text: text.to_string(),
            kind,
        };
        post(window, WM_NOTIFY_USER);
    }
}

fn post(window: isize, message: u32) {
    let window = HWND(window as _);
    let _ = unsafe { PostMessageW(Some(window), message, WPARAM(0), LPARAM(0)) };
}

pub struct Tray {
    window: Option<isize>,
    shared: Arc<Shared>,
}

impl Tray {
    /// `tell` runs on the tray's thread.
    pub fn spawn(tell: impl Fn(Request) + Send + 'static) -> Self {
        let shared = Arc::new(Shared {
            paused: AtomicBool::new(false),
            notice: Mutex::default(),
            check_for_updates: Arc::default(),
        });
        let tray_shared = shared.clone();
        let (sender, receiver) = mpsc::channel();
        thread::spawn(move || {
            STATE.set(Some(State {
                shared: tray_shared.clone(),
                tell: Box::new(tell),
                updater: None,
                icon: HICON::default(),
                taskbar_created: unsafe { RegisterWindowMessageW(w!("TaskbarCreated")) },
            }));
            match create_window() {
                Ok(window) => {
                    let updater = updater(window.0 as isize, tray_shared);
                    with_state(|state| state.updater = Some(updater));
                    sender.send(window.0 as isize).unwrap();
                }
                Err(e) => {
                    eprintln!("The tray icon is not available: {e}");
                    return;
                }
            }
            let mut message = MSG::default();
            while unsafe { GetMessageW(&mut message, None, 0, 0) }.0 > 0 {
                unsafe { DispatchMessageW(&message) };
            }
        });
        Self {
            window: receiver.recv().ok(),
            shared,
        }
    }

    pub fn is_paused(&self) -> bool {
        self.shared.paused.load(Ordering::Relaxed)
    }

    /// Shows a warning, for example about a mistake in the settings file.
    pub fn notify(&self, text: &str) {
        match self.window {
            Some(window) => self.shared.show(window, text, Kind::Warning),
            None => eprintln!("{text}"),
        }
    }

    pub fn check_for_updates(&self, enabled: bool) {
        let setting = &self.shared.check_for_updates;
        setting.store(enabled, Ordering::Relaxed);
    }
}

fn updater(window: isize, shared: Arc<Shared>) -> Updater {
    let enabled = shared.check_for_updates.clone();
    let updater = Updater::new(move |news| match news {
        News::Ready(version) => shared.show(
            window,
            &format!(
                "Version {version} is ready. Click here to restart touchpad and update, \
                 or it installs when you quit."
            ),
            Kind::Update,
        ),
        News::Current => shared.show(window, "You have the newest version.", Kind::Info),
        News::Failed(text) => shared.show(window, &text, Kind::Warning),
    });
    // A build made while developing must not offer to replace itself.
    if !cfg!(debug_assertions) {
        updater.watch(enabled);
    }
    updater
}

struct State {
    shared: Arc<Shared>,
    tell: Box<dyn Fn(Request)>,
    /// Set right after the window exists.
    updater: Option<Updater>,
    icon: HICON,
    /// Explorer broadcasts this message after it restarts.
    taskbar_created: u32,
}

thread_local!(static STATE: RefCell<Option<State>> = const { RefCell::new(None) });

/// Returns `None` if the state is in use. Windows can deliver a message from
/// another program while this thread waits for the taskbar to answer.
fn with_state<T>(run: impl FnOnce(&mut State) -> T) -> Option<T> {
    STATE.with(|state| state.try_borrow_mut().ok()?.as_mut().map(run))
}

fn create_window() -> Result<HWND> {
    let class = WNDCLASSW {
        lpfnWndProc: Some(on_message),
        lpszClassName: CLASS,
        ..Default::default()
    };
    unsafe {
        RegisterClassW(&class);
        // Hidden, but not message-only, because those miss broadcasts.
        let window = CreateWindowExW(
            WS_EX_TOOLWINDOW,
            class.lpszClassName,
            w!("touchpad"),
            WS_POPUP,
            0,
            0,
            0,
            0,
            None,
            None,
            None,
            None,
        )?;
        with_state(|state| state.update_icon(window, NIM_ADD));
        Ok(window)
    }
}

extern "system" fn on_message(
    window: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match message {
        WM_ICON => {
            if matches!(lparam.0 as u32, WM_LBUTTONUP | WM_RBUTTONUP) {
                // The state is not borrowed here, because the menu runs its
                // own message loop that can call this function again.
                let paused = with_state(|s| s.shared.paused.load(Ordering::Relaxed));
                let status = with_state(|s| s.updater.as_ref().map(Updater::status)).flatten();
                let status = status.unwrap_or(Status::Idle);
                let choice = open_menu(window, paused == Some(true), status);
                with_state(|state| state.run(window, choice, status));
            } else if lparam.0 as u32 == NIN_BALLOONUSERCLICK {
                with_state(|state| {
                    let kind = state.shared.notice.lock().unwrap().kind;
                    if kind == Kind::Update {
                        state.restart_to_update(window);
                    }
                });
            }
        }
        WM_NOTIFY_USER => {
            with_state(|state| state.show_notice(window));
        }
        WM_SETTINGS_CHANGED => {
            with_state(|state| (state.tell)(Request::ReloadSettings));
        }
        // Windows sends this when the user switches between light and dark.
        WM_SETTINGCHANGE => {
            with_state(|state| state.update_icon(window, NIM_MODIFY));
        }
        _ => {
            let created = with_state(|s| s.taskbar_created == message) == Some(true);
            if created {
                with_state(|state| state.update_icon(window, NIM_ADD));
            }
            return unsafe { DefWindowProcW(window, message, wparam, lparam) };
        }
    }
    LRESULT(0)
}

/// Returns the chosen item, or 0 if the user closed the menu.
fn open_menu(window: HWND, paused: bool, status: Status) -> usize {
    let (update, enabled) = match status {
        Status::Idle => ("Check for updates".to_string(), MF_ENABLED),
        Status::Busy => ("Checking for updates".to_string(), MF_GRAYED),
        Status::Ready(version) => (format!("Restart to update to {version}"), MF_ENABLED),
    };
    let checked = if paused { MF_CHECKED } else { MF_UNCHECKED };
    let mut cursor = POINT::default();
    unsafe {
        let Ok(menu) = CreatePopupMenu() else {
            return 0;
        };
        let _ = AppendMenuW(menu, MF_STRING, SETTINGS, w!("Settings"));
        let _ = AppendMenuW(menu, MF_STRING | checked, PAUSE, w!("Pause"));
        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, None);
        let _ = AppendMenuW(menu, MF_STRING | enabled, UPDATE, &HSTRING::from(update));
        let _ = AppendMenuW(menu, MF_STRING, QUIT, w!("Quit"));
        let _ = GetCursorPos(&mut cursor);
        // Without this the menu stays open when the user clicks elsewhere.
        let _ = SetForegroundWindow(window);
        let flags = TPM_RETURNCMD | TPM_NONOTIFY | TPM_RIGHTBUTTON | TPM_BOTTOMALIGN;
        let choice = TrackPopupMenu(menu, flags, cursor.x, cursor.y, None, window, None);
        let _ = DestroyMenu(menu);
        choice.0 as usize
    }
}

impl State {
    /// `status` is what the menu showed.
    fn run(&mut self, window: HWND, choice: usize, status: Status) {
        match choice {
            SETTINGS => self.open_settings(),
            PAUSE => {
                self.shared.paused.fetch_xor(true, Ordering::Relaxed);
                self.update_icon(window, NIM_MODIFY);
            }
            UPDATE => match status {
                Status::Ready(_) => self.restart_to_update(window),
                _ => self.updater.iter().for_each(Updater::check_now),
            },
            QUIT => {
                if let Some(Err(e)) = self.updater.as_ref().map(Updater::install) {
                    eprintln!("The update was not installed: {e}");
                }
                self.close(window, Request::Quit);
            }
            _ => {}
        }
    }

    fn restart_to_update(&self, window: HWND) {
        match self.updater.as_ref().map(Updater::install) {
            Some(Ok(true)) => self.close(window, Request::Restart),
            Some(Err(e)) => {
                let text = format!("The update was not installed. {e}");
                self.shared.show(window.0 as isize, &text, Kind::Warning);
            }
            Some(Ok(false)) | None => {}
        }
    }

    fn close(&self, window: HWND, request: Request) {
        let data = self.data(window);
        let _ = unsafe { Shell_NotifyIconW(NIM_DELETE, &data) };
        (self.tell)(request);
    }

    /// The window is its own process, so closing it frees all of its memory.
    fn open_settings(&self) {
        let started = env::current_exe()
            .and_then(|program| Command::new(program).arg(settings::ARGUMENT).spawn());
        if let Err(e) = started {
            eprintln!("The settings window did not start: {e}");
        }
    }

    fn data(&self, window: HWND) -> NOTIFYICONDATAW {
        NOTIFYICONDATAW {
            cbSize: size_of::<NOTIFYICONDATAW>() as u32,
            hWnd: window,
            uID: ICON_ID,
            ..Default::default()
        }
    }

    fn update_icon(&mut self, window: HWND, change: NOTIFY_ICON_MESSAGE) {
        let paused = self.shared.paused.load(Ordering::Relaxed);
        let size = unsafe { GetSystemMetrics(SM_CXSMICON) };
        let icon = draw_icon(size, theme::taskbar_is_light(), paused).icon();
        let mut data = self.data(window);
        data.uFlags = NIF_ICON | NIF_MESSAGE | NIF_TIP;
        data.uCallbackMessage = WM_ICON;
        data.hIcon = icon;
        let tip = if paused {
            "touchpad (paused)"
        } else {
            "touchpad"
        };
        copy_text(tip, &mut data.szTip);
        unsafe {
            let _ = Shell_NotifyIconW(change, &data);
            let previous = std::mem::replace(&mut self.icon, icon);
            if !previous.is_invalid() {
                let _ = DestroyIcon(previous);
            }
        }
    }

    fn show_notice(&self, window: HWND) {
        let mut data = self.data(window);
        data.uFlags = NIF_INFO;
        let notice = self.shared.notice.lock().unwrap();
        data.dwInfoFlags = match notice.kind {
            Kind::Warning => NIIF_WARNING,
            Kind::Info | Kind::Update => NIIF_INFO,
        };
        copy_text("touchpad", &mut data.szInfoTitle);
        copy_text(&notice.text, &mut data.szInfo);
        let _ = unsafe { Shell_NotifyIconW(NIM_MODIFY, &data) };
    }
}

/// Copies as much as fits and leaves room for the final zero.
fn copy_text(text: &str, target: &mut [u16]) {
    let room = target.len() - 1;
    for (slot, unit) in target[..room].iter_mut().zip(text.encode_utf16()) {
        *slot = unit;
    }
}

/// A touchpad outline with a bold bar on each active edge.
pub fn draw_icon(size: i32, light: bool, paused: bool) -> Canvas {
    let mut canvas = Canvas::new(size, size);
    let unit = size as f32 / 16.0;
    let rect = |x: f32, y: f32, w: f32, h: f32| Rect {
        x: x * unit,
        y: y * unit,
        w: w * unit,
        h: h * unit,
    };
    let color = if light { 0x00_00_00_00 } else { 0x00_FF_FF_FF };
    let (outline, edges) = if paused {
        (0x40_00_00_00 | color, 0x70_00_00_00 | color)
    } else {
        (0x90_00_00_00 | color, 0xFF_00_00_00 | color)
    };
    canvas.outline(rect(1.5, 2.5, 13.0, 11.0), 2.0 * unit, unit, outline);
    canvas.fill(rect(0.0, 4.0, 3.0, 7.0), 1.0 * unit, edges);
    canvas.fill(rect(13.0, 4.0, 3.0, 7.0), 1.0 * unit, edges);
    canvas.fill(rect(4.5, 12.0, 7.0, 3.0), 1.0 * unit, edges);
    canvas
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn long_text_is_cut_and_ends_with_zero() {
        let mut target = [0u16; 4];
        copy_text("abcdef", &mut target);
        assert_eq!(target, [97, 98, 99, 0]);
    }

    /// Writes pictures of the icon to `target/preview`.
    #[test]
    #[ignore = "writes files"]
    fn preview() {
        std::fs::create_dir_all("target/preview").unwrap();
        for (name, size, light, paused) in [
            ("icon-dark", 16, false, false),
            ("icon-light", 32, true, false),
            ("icon-paused", 32, false, true),
        ] {
            let canvas = draw_icon(size, light, paused);
            let bytes: Vec<u8> = canvas
                .pixels()
                .iter()
                .flat_map(|p| p.to_le_bytes())
                .collect();
            std::fs::write(format!("target/preview/{name}-{size}x{size}.bgra"), bytes).unwrap();
        }
    }
}
