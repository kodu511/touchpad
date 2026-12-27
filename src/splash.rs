//! The logo animation that plays when the user starts the app. It runs as its
//! own process, so all of its memory is free afterwards.
//!
//! - `touchpad splash` plays it.
//! - `touchpad splash first` also opens the settings window at the end.
//! - `touchpad splash 3000,0` plays it on the screen that has this point.

use std::process::Command;
use std::time::{Duration, Instant};
use std::{env, io, thread};

use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::Graphics::Dwm::DwmFlush;
use windows::Win32::Graphics::Gdi::{
    GetMonitorInfoW, MONITOR_DEFAULTTOPRIMARY, MONITORINFO, MonitorFromPoint,
};
use windows::Win32::UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{Result, w};

use crate::canvas::{Align, Canvas, Rect, Style};
use crate::{fonts, logo, settings, theme};

/// Shows this window instead of the app.
pub const ARGUMENT: &str = "splash";
const FIRST: &str = "first";

/// Sizes in pixels at 100% scaling.
const WIDTH: f32 = 540.0;
const HEIGHT: f32 = 356.0;
const PADDING: f32 = 50.0;
const CORNER: f32 = 20.0;
const LOGO: f32 = 125.0;
const NAME: &str = "touchpad";
/// The name fills the width between the paddings at this size and tracking.
const NAME_SIZE: f32 = 79.0;
const NAME_TRACKING: f32 = -4.5;
const NAME_TOP: f32 = 207.5;
const NAME_HEIGHT: f32 = 120.0;
/// The name comes up from behind this line.
const NAME_EDGE: f32 = 313.0;
const NAME_RISE: f32 = 85.0;

const BACKGROUND: u32 = 0xFF_22_27_2A;
const RIM: u32 = 0x1C_FF_FF_FF;
const TEXT: u32 = 0xFF_F0_F3_F7;

/// Times in seconds. The delays and lengths are those of the launch video.
const FADE_IN: f32 = 0.12;
const BAR_STARTS: [f32; 3] = [0.12, 0.24, 0.36];
const BAR_TIME: f32 = 0.42;
const NAME_START: f32 = 0.30;
const NAME_TIME: f32 = 0.38;
/// The finished logo stays until here.
const FADE_OUT: f32 = 1.6;
const END: f32 = 1.85;

/// Starts the animation in its own process.
pub fn start(first: bool) -> io::Result<()> {
    let mut command = Command::new(env::current_exe()?);
    command.arg(ARGUMENT);
    if first {
        command.arg(FIRST);
    }
    let child = command.spawn()?;
    // Windows lets only the program that the user started come to the front, so
    // that right is passed on. Without it the window opens behind the others.
    let _ = unsafe { AllowSetForegroundWindow(child.id()) };
    Ok(())
}

pub fn run(options: &[String]) -> Result<()> {
    let first = options.iter().any(|option| option == FIRST);
    let point = options.iter().find_map(|option| {
        let (x, y) = option.split_once(',')?;
        Some(POINT {
            x: x.parse().ok()?,
            y: y.parse().ok()?,
        })
    });
    let shown = Splash::open(point, first).and_then(|splash| {
        splash.play(first)?;
        Ok(splash)
    });
    if !first {
        return shown.map(drop);
    }
    // A problem with the animation must not keep the settings from opening.
    let splash = shown
        .inspect_err(|e| eprintln!("The start animation is not available: {e}"))
        .ok();
    settings::run(splash)
}

pub struct Splash {
    window: HWND,
    scale: f32,
    corner: POINT,
}

impl Splash {
    /// Opens on the screen with `point`, or else the one with the cursor.
    /// `active` makes it the window in front, so the settings can follow it.
    fn open(point: Option<POINT>, active: bool) -> Result<Self> {
        let class = WNDCLASSW {
            lpfnWndProc: Some(on_message),
            lpszClassName: w!("TouchpadSplash"),
            hCursor: unsafe { LoadCursorW(None, IDC_ARROW)? },
            ..Default::default()
        };
        // Stays out of the taskbar and Alt+Tab, and lets clicks through.
        let mut style = WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_TOOLWINDOW | WS_EX_TOPMOST;
        if !active {
            style |= WS_EX_NOACTIVATE;
        }
        let mut info = MONITORINFO {
            cbSize: size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        let (mut dpi, mut unused) = (96, 96);
        unsafe {
            let point = point.unwrap_or_else(|| {
                let mut cursor = POINT::default();
                let _ = GetCursorPos(&mut cursor);
                cursor
            });
            let monitor = MonitorFromPoint(point, MONITOR_DEFAULTTOPRIMARY);
            GetMonitorInfoW(monitor, &mut info).ok()?;
            GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &mut dpi, &mut unused)?;
            let scale = dpi as f32 / 96.0;
            let (w, h) = size(scale);
            let area = info.rcWork;
            let corner = POINT {
                x: (area.left + area.right - w) / 2,
                y: (area.top + area.bottom - h) / 2,
            };
            RegisterClassW(&class);
            let window = CreateWindowExW(
                style,
                class.lpszClassName,
                w!("touchpad"),
                WS_POPUP,
                corner.x,
                corner.y,
                w,
                h,
                None,
                None,
                None,
                None,
            )?;
            Ok(Self {
                window,
                scale,
                corner,
            })
        }
    }

    /// Returns at the end of the animation. With `stay` the finished logo
    /// remains until the splash is dropped.
    fn play(&self, stay: bool) -> Result<()> {
        fonts::add();
        let (w, h) = size(self.scale);
        let mut canvas = Canvas::new(w, h);
        let moving = theme::wants_animation();
        let began = Instant::now();
        let mut visible = false;
        loop {
            let time = began.elapsed().as_secs_f32();
            if time >= if stay { FADE_OUT } else { END } {
                return Ok(());
            }
            // Without animations the finished logo appears and disappears.
            let shown = if moving { time } else { FADE_OUT };
            canvas.pixels_mut().fill(0);
            draw(&mut canvas, self.scale, shown);
            canvas.show_faded(self.window, Some(self.corner), opacity(shown))?;
            if !visible {
                visible = true;
                self.bring_up();
            }
            pump();
            // Waits for the next frame of the screen.
            if !moving || unsafe { DwmFlush() }.is_err() {
                thread::sleep(Duration::from_millis(15));
            }
        }
    }

    fn bring_up(&self) {
        unsafe {
            if WINDOW_EX_STYLE(GetWindowLongW(self.window, GWL_EXSTYLE) as u32)
                .contains(WS_EX_NOACTIVATE)
            {
                let _ = ShowWindow(self.window, SW_SHOWNOACTIVATE);
            } else {
                let _ = ShowWindow(self.window, SW_SHOWNORMAL);
                let _ = SetForegroundWindow(self.window);
            }
        }
    }

    /// The upper left corner on the screen.
    pub fn corner(&self) -> POINT {
        self.corner
    }
}

impl Drop for Splash {
    fn drop(&mut self) {
        let _ = unsafe { DestroyWindow(self.window) };
    }
}

extern "system" fn on_message(
    window: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    unsafe { DefWindowProcW(window, message, wparam, lparam) }
}

/// Handles waiting messages, so Windows does not call the window frozen.
fn pump() {
    let mut message = MSG::default();
    while unsafe { PeekMessageW(&mut message, None, 0, 0, PM_REMOVE) }.as_bool() {
        unsafe { DispatchMessageW(&message) };
    }
}

fn size(scale: f32) -> (i32, i32) {
    (
        (WIDTH * scale).round() as i32,
        (HEIGHT * scale).round() as i32,
    )
}

fn opacity(time: f32) -> f32 {
    let end = 1.0 - (time - FADE_OUT) / (END - FADE_OUT);
    (time / FADE_IN).min(end).clamp(0.0, 1.0)
}

/// How far a movement is, from 0 to 1. It starts fast and slows down.
fn progress(time: f32, start: f32, length: f32) -> f32 {
    let left = 1.0 - ((time - start) / length).clamp(0.0, 1.0);
    1.0 - left.powi(3)
}

fn draw(canvas: &mut Canvas, scale: f32, time: f32) {
    let rect = |x: f32, y: f32, w: f32, h: f32| Rect {
        x: x * scale,
        y: y * scale,
        w: w * scale,
        h: h * scale,
    };
    canvas.fill(rect(0.0, 0.0, WIDTH, HEIGHT), CORNER * scale, BACKGROUND);
    let name = progress(time, NAME_START, NAME_TIME);
    if name > 0.0 {
        let style = Style {
            font: fonts::BOLD,
            size: NAME_SIZE * scale,
            align: Align::Left,
            wrap: false,
        };
        let y = NAME_TOP + NAME_RISE * (1.0 - name);
        for (i, letter) in NAME.char_indices() {
            let before = canvas.text_width(&NAME[..i], style) / scale;
            let x = PADDING + before + NAME_TRACKING * i as f32;
            // The spare width keeps the letter from being cut.
            let place = rect(x, y, 2.0 * NAME_SIZE, NAME_HEIGHT);
            canvas.text(letter.encode_utf8(&mut [0; 4]), style, place, TEXT);
        }
        // Hides the part of the name that is still below the line.
        let below = rect(
            PADDING / 2.0,
            NAME_EDGE,
            WIDTH - PADDING,
            HEIGHT - NAME_EDGE,
        );
        canvas.fill(below, 0.0, BACKGROUND);
    }
    let bars = BAR_STARTS.map(|start| progress(time, start, BAR_TIME));
    let corner = (PADDING * scale, PADDING * scale);
    logo::draw(canvas, corner, LOGO * scale, bars);
    let rim = rect(0.5, 0.5, WIDTH - 1.0, HEIGHT - 1.0);
    canvas.outline(rim, (CORNER - 0.5) * scale, scale, RIM);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_logo_is_finished_before_it_fades() {
        for start in BAR_STARTS {
            assert_eq!(progress(FADE_OUT, start, BAR_TIME), 1.0);
            assert_eq!(progress(start, start, BAR_TIME), 0.0);
        }
        assert_eq!(progress(FADE_OUT, NAME_START, NAME_TIME), 1.0);
        assert_eq!(opacity(0.0), 0.0);
        assert_eq!(opacity(FADE_OUT), 1.0);
        assert_eq!(opacity(END), 0.0);
    }

    /// Writes frames of the animation to `target/preview`.
    #[test]
    #[ignore = "writes files"]
    fn preview() {
        fonts::add();
        std::fs::create_dir_all("target/preview").unwrap();
        for (scale, times) in [
            (1.0, &[0.2, 0.35, 0.45, 0.6, FADE_OUT][..]),
            (2.0, &[FADE_OUT][..]),
        ] {
            let (w, h) = size(scale);
            for time in times {
                let mut canvas = Canvas::new(w, h);
                draw(&mut canvas, scale, *time);
                let bytes: Vec<u8> = canvas
                    .pixels()
                    .iter()
                    .flat_map(|p| p.to_le_bytes())
                    .collect();
                let ms = (time * 1000.0).round();
                std::fs::write(format!("target/preview/splash-{ms}-{w}x{h}.bgra"), bytes).unwrap();
            }
        }
    }
}
