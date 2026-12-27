//! Finds the open windows, takes pictures of them, and brings one to the front.

use std::{mem::size_of, ptr::null_mut};

use windows_live::{
    Win32::{
        Foundation::{CloseHandle, HWND, LPARAM, RECT, SIZE, WPARAM},
        Graphics::{
            Dwm::{
                DWMWA_CLOAKED, DWMWA_EXTENDED_FRAME_BOUNDS, DWMWINDOWATTRIBUTE,
                DwmGetWindowAttribute,
            },
            Gdi::{
                ANTIALIASED_QUALITY, BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BitBlt, CAPTUREBLT,
                CLIP_DEFAULT_PRECIS, CreateCompatibleDC, CreateDIBSection, CreateFontW,
                DEFAULT_CHARSET, DIB_RGB_COLORS, DT_CALCRECT, DT_END_ELLIPSIS, DT_NOPREFIX,
                DT_SINGLELINE, DeleteDC, DeleteObject, DrawTextW, GdiFlush, GetDC, GetDIBits,
                GetMonitorInfoW, HBITMAP, HDC, HGDIOBJ, MONITOR_DEFAULTTONEAREST, MONITORINFO,
                MonitorFromWindow, OUT_DEFAULT_PRECIS, ReleaseDC, SRCCOPY, SelectObject,
                SetBkColor, SetTextColor,
            },
        },
        Storage::{
            EnhancedStorage::PKEY_AppUserModel_ID,
            Xps::{PRINT_WINDOW_FLAGS, PrintWindow},
        },
        System::Threading::{
            AttachThreadInput, GetCurrentThreadId, OpenProcess, PROCESS_NAME_WIN32,
            PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
        },
        UI::{
            Input::KeyboardAndMouse::{
                INPUT, INPUT_0, INPUT_KEYBOARD, KEYBDINPUT, KEYEVENTF_KEYUP, SendInput, VIRTUAL_KEY,
            },
            Shell::{
                IShellItemImageFactory,
                PropertiesSystem::{IPropertyStore, SHGetPropertyStoreForWindow},
                SHCreateItemFromParsingName, SIIGBF_ICONONLY,
            },
            WindowsAndMessaging::{
                BringWindowToTop, DI_NORMAL, DrawIconEx, EnumWindows, GCLP_HICON, GW_OWNER,
                GWL_EXSTYLE, GetClassLongPtrW, GetClassNameW, GetForegroundWindow, GetWindow,
                GetWindowLongW, GetWindowPlacement, GetWindowRect, GetWindowTextW,
                GetWindowThreadProcessId, HICON, ICON_BIG, IsHungAppWindow, IsIconic, IsWindow,
                IsWindowVisible, IsZoomed, SMTO_ABORTIFHUNG, SW_RESTORE, SendMessageTimeoutW,
                SetForegroundWindow, ShowWindowAsync, WINDOWPLACEMENT, WM_GETICON,
                WPF_RESTORETOMAXIMIZED, WS_EX_APPWINDOW, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW,
            },
        },
    },
    core::{BOOL, HSTRING, w},
};

/// A picture with four bytes for each pixel: blue, green, red and how solid it is.
pub struct Picture {
    pub width: u32,
    pub height: u32,
    pub pixels: Vec<u8>,
}

/// A place on the desktop, in pixels.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Area {
    pub left: i32,
    pub top: i32,
    pub width: i32,
    pub height: i32,
}

impl From<RECT> for Area {
    fn from(r: RECT) -> Self {
        Self {
            left: r.left,
            top: r.top,
            width: r.right - r.left,
            height: r.bottom - r.top,
        }
    }
}

impl Area {
    pub fn is_inside(&self, other: &Area, slack: i32) -> bool {
        self.left >= other.left - slack
            && self.top >= other.top - slack
            && self.left + self.width <= other.left + other.width + slack
            && self.top + self.height <= other.top + other.height + slack
    }
}

#[derive(Clone, Debug)]
pub struct Window {
    /// The window's handle. A number, so that other threads can use it too.
    pub id: isize,
    pub owner: (u32, u32),
    pub title: String,
    pub minimized: bool,
    pub maximized: bool,
    /// What the eye sees of the window, or will see once it is no longer minimized.
    pub area: Area,
}

fn handle(id: isize) -> HWND {
    HWND(id as *mut _)
}

pub fn owner(id: isize) -> Option<(u32, u32)> {
    let mut process = 0;
    let thread = unsafe { GetWindowThreadProcessId(handle(id), Some(&mut process)) };
    (thread != 0).then_some((process, thread))
}

fn attribute<T: Default>(window: HWND, which: DWMWINDOWATTRIBUTE) -> Option<T> {
    let mut value = T::default();
    let size = size_of::<T>() as u32;
    unsafe { DwmGetWindowAttribute(window, which, (&raw mut value).cast(), size) }.ok()?;
    Some(value)
}

/// The desktop and the taskbar are windows too.
const NOT_APPS: [&str; 4] = [
    "Progman",
    "WorkerW",
    "Shell_TrayWnd",
    "Shell_SecondaryTrayWnd",
];

/// Whether Alt+Tab would show it.
fn is_app(window: HWND) -> bool {
    unsafe {
        if !IsWindowVisible(window).as_bool() {
            return false;
        }
        let style = GetWindowLongW(window, GWL_EXSTYLE) as u32;
        if style & WS_EX_APPWINDOW.0 == 0
            && (style & (WS_EX_TOOLWINDOW.0 | WS_EX_NOACTIVATE.0) != 0
                || GetWindow(window, GW_OWNER).is_ok_and(|owner| !owner.is_invalid()))
        {
            return false;
        }
        // Windows hides some windows this way, such as those on other desktops.
        if attribute::<u32>(window, DWMWA_CLOAKED).is_some_and(|cloaked| cloaked != 0) {
            return false;
        }
        let mut class = [0u16; 64];
        let length = GetClassNameW(window, &mut class) as usize;
        !NOT_APPS.contains(&String::from_utf16_lossy(&class[..length]).as_str())
    }
}

fn title(window: HWND) -> String {
    let mut text = [0u16; 256];
    let length = unsafe { GetWindowTextW(window, &mut text) } as usize;
    String::from_utf16_lossy(&text[..length])
}

/// The screen that a window is on, and the part of it without the taskbar.
fn screen_of(window: HWND) -> (Area, Area) {
    let mut info = MONITORINFO {
        cbSize: size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    unsafe {
        let _ = GetMonitorInfoW(
            MonitorFromWindow(window, MONITOR_DEFAULTTONEAREST),
            &mut info,
        );
    }
    (info.rcMonitor.into(), info.rcWork.into())
}

fn describe(window: HWND) -> Option<Window> {
    let title = title(window);
    if title.is_empty() {
        return None;
    }
    let owner = owner(window.0 as isize)?;
    let minimized = unsafe { IsIconic(window) }.as_bool();
    let mut maximized = unsafe { IsZoomed(window) }.as_bool();
    let area = if minimized {
        let mut placement = WINDOWPLACEMENT {
            length: size_of::<WINDOWPLACEMENT>() as u32,
            ..Default::default()
        };
        unsafe { GetWindowPlacement(window, &mut placement) }.ok()?;
        maximized = placement.flags.contains(WPF_RESTORETOMAXIMIZED);
        if maximized {
            screen_of(window).1
        } else {
            placement.rcNormalPosition.into()
        }
    } else {
        visible_area(window)?
    };
    (area.width > 0 && area.height > 0).then_some(Window {
        id: window.0 as isize,
        owner,
        title,
        minimized,
        maximized,
        area,
    })
}

/// Without the wide invisible edges that Windows gives a window for resizing.
fn visible_area(window: HWND) -> Option<Area> {
    let mut whole = RECT::default();
    unsafe { GetWindowRect(window, &mut whole) }.ok()?;
    Some(
        attribute::<RECT>(window, DWMWA_EXTENDED_FRAME_BOUNDS)
            .unwrap_or(whole)
            .into(),
    )
}

pub struct Desktop {
    /// The one used last comes first.
    pub windows: Vec<Window>,
    /// Whether the first window is the one in front, and not the desktop itself.
    pub in_front: bool,
    pub screen: Area,
}

unsafe extern "system" fn collect(window: HWND, list: LPARAM) -> BOOL {
    let list = unsafe { &mut *(list.0 as *mut Vec<HWND>) };
    list.push(window);
    true.into()
}

pub fn look() -> Desktop {
    let mut all: Vec<HWND> = vec![];
    // From front to back, which is also the order in which they were used.
    let _ = unsafe { EnumWindows(Some(collect), LPARAM(&raw mut all as isize)) };
    let mut windows: Vec<_> = all
        .into_iter()
        .filter(|w| is_app(*w))
        .filter_map(describe)
        .collect();
    let front = unsafe { GetForegroundWindow() };
    // Windows that always stay on top would otherwise come first.
    let place = windows.iter().position(|w| w.id == front.0 as isize);
    if let Some(i) = place {
        windows[..=i].rotate_right(1);
    }
    Desktop {
        windows,
        in_front: place.is_some(),
        screen: screen_of(front).0,
    }
}

/// A DIB section owns the pixels until the last upload is finished.
struct Bitmap {
    handle: HBITMAP,
    bits: *mut u8,
    len: usize,
}

// The capture thread flushes GDI and deselects the bitmap before sending it.
// The receiving thread owns the only reference and only reads the pixels.
unsafe impl Send for Bitmap {}

impl Bitmap {
    fn pixels(&self) -> &[u8] {
        unsafe { std::slice::from_raw_parts(self.bits, self.len) }
    }

    fn pixels_mut(&mut self) -> &mut [u8] {
        unsafe { std::slice::from_raw_parts_mut(self.bits, self.len) }
    }

    fn opaque(&mut self) {
        self.pixels_mut()
            .iter_mut()
            .skip(3)
            .step_by(4)
            .for_each(|alpha| *alpha = 255);
    }
}

impl Drop for Bitmap {
    fn drop(&mut self) {
        unsafe {
            let _ = DeleteObject(self.handle.into());
        }
    }
}

struct Drawing {
    dc: HDC,
    before: HGDIOBJ,
}

struct Canvas {
    drawing: Drawing,
    bitmap: Bitmap,
    width: i32,
    height: i32,
}

fn header(width: i32, height: i32) -> BITMAPINFO {
    BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: width,
            biHeight: -height, // from top to bottom
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        },
        ..Default::default()
    }
}

impl Canvas {
    fn new(width: i32, height: i32) -> Option<Self> {
        if width <= 0 || height <= 0 || width > 16384 || height > 16384 {
            return None;
        }
        unsafe {
            let mut bits = null_mut();
            let bitmap = CreateDIBSection(
                None,
                &header(width, height),
                DIB_RGB_COLORS,
                &mut bits,
                None,
                0,
            )
            .ok()?;
            let dc = CreateCompatibleDC(None);
            let before = SelectObject(dc, bitmap.into());
            Some(Self {
                drawing: Drawing { dc, before },
                bitmap: Bitmap {
                    handle: bitmap,
                    bits: bits.cast(),
                    len: (width * height * 4) as usize,
                },
                width,
                height,
            })
        }
    }

    fn pixels(&self) -> &[u8] {
        // The bitmap lives as long as the canvas and has this many bytes.
        self.bitmap.pixels()
    }

    /// Pack the visible rectangle at the start of the bitmap. Rows move towards
    /// the beginning, so each source row is still intact when it is copied.
    fn crop(&mut self, left: i32, top: i32, width: i32, height: i32) -> Option<()> {
        let (l, t) = (left.clamp(0, self.width), top.clamp(0, self.height));
        let (r, b) = (
            (left + width).clamp(0, self.width),
            (top + height).clamp(0, self.height),
        );
        if r <= l || b <= t {
            return None;
        }
        let pitch = (self.width * 4) as usize;
        let row_size = ((r - l) * 4) as usize;
        let pixels = self.bitmap.pixels_mut();
        if l != 0 || t != 0 || r != self.width {
            for y in t..b {
                let from = y as usize * pitch + (l * 4) as usize;
                pixels.copy_within(from..from + row_size, (y - t) as usize * row_size);
            }
        }
        self.width = r - l;
        self.height = b - t;
        self.bitmap.len = row_size * self.height as usize;
        self.bitmap.opaque();
        Some(())
    }

    fn into_photo(self) -> Photo {
        drop(self.drawing);
        Photo {
            width: self.width as u32,
            height: self.height as u32,
            bitmap: self.bitmap,
        }
    }
}

#[cfg(test)]
#[test]
fn cropped_bitmap_survives_capture_thread() {
    let photo = std::thread::spawn(|| {
        let mut canvas = Canvas::new(4, 3).unwrap();
        for (i, p) in canvas.bitmap.pixels_mut().chunks_exact_mut(4).enumerate() {
            p.copy_from_slice(&[i as u8, 0, 0, 0]);
        }
        canvas.crop(1, 1, 2, 2).unwrap();
        canvas.into_photo()
    })
    .join()
    .unwrap();
    assert_eq!(
        photo.pixels(),
        [5, 0, 0, 255, 6, 0, 0, 255, 9, 0, 0, 255, 10, 0, 0, 255]
    );
}

impl Drop for Drawing {
    fn drop(&mut self) {
        unsafe {
            SelectObject(self.dc, self.before);
            let _ = DeleteDC(self.dc);
        }
    }
}

pub struct Screenshot {
    canvas: Canvas,
}

impl Screenshot {
    pub fn take(area: Area) -> Option<Self> {
        let mut canvas = Canvas::new(area.width, area.height)?;
        unsafe {
            let screen = GetDC(None);
            let copied = BitBlt(
                canvas.drawing.dc,
                0,
                0,
                area.width,
                area.height,
                Some(screen),
                area.left,
                area.top,
                SRCCOPY | CAPTUREBLT,
            );
            ReleaseDC(None, screen);
            copied.ok()?;
            if !GdiFlush().as_bool() {
                return None;
            }
            // GDI leaves the alpha channel undefined. Make the screen opaque in place.
            canvas.bitmap.opaque();
        }
        Some(Self { canvas })
    }

    pub fn pixels(&self) -> &[u8] {
        self.canvas.pixels()
    }
}

/// Also takes windows that Windows draws with the graphics card, such as browsers.
const PW_RENDERFULLCONTENT: PRINT_WINDOW_FLAGS = PRINT_WINDOW_FLAGS(2);

pub struct Photo {
    pub width: u32,
    pub height: u32,
    bitmap: Bitmap,
}

impl Photo {
    pub fn pixels(&self) -> &[u8] {
        self.bitmap.pixels()
    }
}

/// Takes a picture of a window, even if others cover it. A busy program can make this slow.
pub fn photograph(window: &Window) -> Option<Photo> {
    #[cfg(feature = "simulate")]
    if let Some(picture) = stand_in(window) {
        let mut canvas = Canvas::new(picture.width as i32, picture.height as i32)?;
        if canvas.bitmap.len != picture.pixels.len() {
            return None;
        }
        canvas.bitmap.pixels_mut().copy_from_slice(&picture.pixels);
        return Some(canvas.into_photo());
    }
    let target = handle(window.id);
    if window.minimized || unsafe { IsHungAppWindow(target) }.as_bool() {
        return None;
    }
    let mut whole = RECT::default();
    unsafe { GetWindowRect(target, &mut whole) }.ok()?;
    let whole = Area::from(whole);
    let mut canvas = Canvas::new(whole.width, whole.height)?;
    if !unsafe { PrintWindow(target, canvas.drawing.dc, PW_RENDERFULLCONTENT) }.as_bool() {
        return None;
    }
    let seen = visible_area(target)?;
    if !unsafe { GdiFlush() }.as_bool() {
        return None;
    }
    canvas.crop(
        seen.left - whole.left,
        seen.top - whole.top,
        seen.width,
        seen.height,
    )?;
    let picture = canvas.into_photo();
    // Some programs give an empty picture. Their icon says more.
    let empty = picture
        .pixels()
        .chunks_exact(4)
        .step_by(97)
        .all(|p| p[..3] == [0; 3]);
    (!empty).then_some(picture)
}

/// Wine cannot take pictures of other programs. For looking at the switcher there, JOYSHIFT_PICTURES names
/// a folder with raw pixels, such as "Notepad-1280x800.bgra" for a window with Notepad in its title.
#[cfg(feature = "simulate")]
fn stand_in(window: &Window) -> Option<Picture> {
    let folder = std::env::var_os("JOYSHIFT_PICTURES")?;
    std::fs::read_dir(folder).ok()?.flatten().find_map(|file| {
        let name = file.file_name().into_string().ok()?;
        let (title, size) = name.strip_suffix(".bgra")?.rsplit_once('-')?;
        let (width, height) = size.split_once('x')?;
        window.title.contains(title).then_some(Picture {
            width: width.parse().ok()?,
            height: height.parse().ok()?,
            pixels: std::fs::read(file.path()).ok()?,
        })
    })
}

/// Needs COM on this thread.
pub fn icon(window: &Window, size: i32) -> Option<Picture> {
    #[cfg(feature = "simulate")]
    if let Some(picture) = stand_in(&Window {
        title: format!("icon of {}", window.title),
        ..window.clone()
    }) {
        return Some(picture);
    }
    let target = handle(window.id);
    app_name(target)
        .and_then(|name| shell_icon(&format!("shell:AppsFolder\\{name}"), size))
        .or_else(|| shell_icon(&program(target)?, size))
        .or_else(|| own_icon(target, size))
}

/// The name under which the Start menu knows the program. Store apps always have one.
fn app_name(window: HWND) -> Option<String> {
    unsafe {
        let store: IPropertyStore = SHGetPropertyStoreForWindow(window).ok()?;
        let name = store.GetValue(&PKEY_AppUserModel_ID).ok()?.to_string();
        (!name.is_empty()).then_some(name)
    }
}

fn program(window: HWND) -> Option<String> {
    let mut path = [0u16; 1024];
    let mut length = path.len() as u32;
    unsafe {
        let mut id = 0;
        GetWindowThreadProcessId(window, Some(&mut id));
        let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, id).ok()?;
        let found = QueryFullProcessImageNameW(
            process,
            PROCESS_NAME_WIN32,
            windows_live::core::PWSTR(path.as_mut_ptr()),
            &mut length,
        );
        let _ = CloseHandle(process);
        found.ok()?;
    }
    Some(String::from_utf16_lossy(&path[..length as usize]))
}

fn shell_icon(name: &str, size: i32) -> Option<Picture> {
    unsafe {
        let item: IShellItemImageFactory =
            SHCreateItemFromParsingName(&HSTRING::from(name), None).ok()?;
        let bitmap = item
            .GetImage(SIZE { cx: size, cy: size }, SIIGBF_ICONONLY)
            .ok()?;
        let mut pixels = vec![0u8; (size * size * 4) as usize];
        let dc = GetDC(None);
        let rows = GetDIBits(
            dc,
            bitmap,
            0,
            size as u32,
            Some(pixels.as_mut_ptr().cast()),
            &mut header(size, size),
            DIB_RGB_COLORS,
        );
        ReleaseDC(None, dc);
        let _ = DeleteObject(bitmap.into());
        (rows == size && pixels.iter().any(|b| *b != 0)).then(|| Picture {
            width: size as u32,
            height: size as u32,
            pixels: undo_blend(pixels),
        })
    }
}

fn own_icon(window: HWND, size: i32) -> Option<Picture> {
    unsafe {
        let mut found = 0usize;
        SendMessageTimeoutW(
            window,
            WM_GETICON,
            WPARAM(ICON_BIG as usize),
            LPARAM(0),
            SMTO_ABORTIFHUNG,
            100,
            Some(&mut found),
        );
        if found == 0 {
            found = GetClassLongPtrW(window, GCLP_HICON);
        }
        if found == 0 {
            return None;
        }
        let canvas = Canvas::new(size, size)?;
        DrawIconEx(
            canvas.drawing.dc,
            0,
            0,
            HICON(found as *mut _),
            size,
            size,
            0,
            None,
            DI_NORMAL,
        )
        .ok()?;
        let mut pixels = canvas.pixels().to_vec();
        // Old icons have no fourth byte.
        if pixels.iter().skip(3).step_by(4).all(|a| *a == 0) {
            pixels
                .chunks_exact_mut(4)
                .filter(|p| p[..3] != [0; 3])
                .for_each(|p| p[3] = 255);
        }
        Some(Picture {
            width: size as u32,
            height: size as u32,
            pixels: undo_blend(pixels),
        })
    }
}

/// Windows stores see-through colors already darkened. The drawing code wants them as they are.
fn undo_blend(mut pixels: Vec<u8>) -> Vec<u8> {
    for p in pixels.chunks_exact_mut(4) {
        let a = u32::from(p[3]);
        if a > 0 {
            p[..3]
                .iter_mut()
                .for_each(|c| *c = (u32::from(*c) * 255 / a).min(255) as u8);
        }
    }
    pixels
}

/// Draws a title in white, at most `widest` pixels wide.
pub fn write(text: &str, size: i32, widest: i32) -> Option<Picture> {
    let mut text: Vec<u16> = text.encode_utf16().collect();
    let flags = DT_SINGLELINE | DT_NOPREFIX | DT_END_ELLIPSIS;
    unsafe {
        let font = CreateFontW(
            -size,
            0,
            0,
            0,
            600,
            0,
            0,
            0,
            DEFAULT_CHARSET,
            OUT_DEFAULT_PRECIS,
            CLIP_DEFAULT_PRECIS,
            ANTIALIASED_QUALITY,
            0,
            w!("Segoe UI"),
        );
        let measure = Canvas::new(1, 1)?;
        let mut area = RECT {
            right: widest,
            ..Default::default()
        };
        let before = SelectObject(measure.drawing.dc, font.into());
        DrawTextW(
            measure.drawing.dc,
            &mut text,
            &mut area,
            flags | DT_CALCRECT,
        );
        SelectObject(measure.drawing.dc, before);
        area.right = area.right.min(widest);
        let canvas = Canvas::new(area.right, area.bottom);
        if let Some(canvas) = &canvas {
            let before = SelectObject(canvas.drawing.dc, font.into());
            SetTextColor(
                canvas.drawing.dc,
                windows_live::Win32::Foundation::COLORREF(0xFFFFFF),
            );
            SetBkColor(
                canvas.drawing.dc,
                windows_live::Win32::Foundation::COLORREF(0),
            );
            DrawTextW(canvas.drawing.dc, &mut text, &mut area, flags);
            SelectObject(canvas.drawing.dc, before);
        }
        let _ = DeleteObject(font.into());
        let canvas = canvas?;
        // White on black: how bright a pixel is says how solid it should be.
        let pixels = canvas
            .pixels()
            .chunks_exact(4)
            .flat_map(|p| [255, 255, 255, p[1]])
            .collect();
        Some(Picture {
            width: canvas.width as u32,
            height: canvas.height as u32,
            pixels,
        })
    }
}

/// Brings a window to the front. Returns whether Windows did it.
pub fn bring_to_front(window: &Window) -> bool {
    let target = handle(window.id);
    unsafe {
        if !IsWindow(Some(target)).as_bool() {
            return false;
        }
        if IsIconic(target).as_bool() {
            let _ = ShowWindowAsync(target, SW_RESTORE);
        }
        // Windows only lets the program that got the last key press do this. No program uses this key.
        let key = |flags| INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: VIRTUAL_KEY(0xE8),
                    dwFlags: flags,
                    ..Default::default()
                },
            },
        };
        SendInput(
            &[key(Default::default()), key(KEYEVENTF_KEYUP)],
            size_of::<INPUT>() as i32,
        );
        let _ = SetForegroundWindow(target);
        if GetForegroundWindow() == target {
            return true;
        }
        // The second way: for a moment, count as part of the program in front.
        let front = GetWindowThreadProcessId(GetForegroundWindow(), None);
        let own = GetCurrentThreadId();
        let joined = front != 0 && AttachThreadInput(own, front, true).as_bool();
        let _ = BringWindowToTop(target);
        let _ = SetForegroundWindow(target);
        if joined {
            let _ = AttachThreadInput(own, front, false);
        }
        GetForegroundWindow() == target
    }
}
