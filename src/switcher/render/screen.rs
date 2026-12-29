//! The surface that receives a frame: an overlay window that DWM blends with the
//! desktop, or memory for tests. Every thread has a small strip to draw into and
//! copies it to the window itself, so no buffer for the whole screen is needed.

use std::ops::Range;
use std::slice;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};

use windows::Win32::Foundation::{COLORREF, E_FAIL, HWND};
use windows::Win32::Graphics::Gdi::{BitBlt, GdiFlush, GetDC, ReleaseDC, SRCCOPY};
use windows::Win32::UI::WindowsAndMessaging::{LWA_ALPHA, SetLayeredWindowAttributes};
use windows::core::Result;

use super::pool::Pool;
#[cfg(test)]
use crate::switcher::Picture;
use crate::switcher::windows::Dib;

/// How many rows a thread draws at a time. A strip this small stays in the cache
/// of its core until it is copied.
const STRIP_ROWS: u32 = 16;

#[repr(C)]
struct Margins {
    left: i32,
    right: i32,
    top: i32,
    bottom: i32,
}

#[link(name = "dwmapi")]
unsafe extern "system" {
    fn DwmExtendFrameIntoClientArea(hwnd: HWND, margins: *const Margins) -> i32;
    fn DwmFlush() -> i32;
}

pub struct Screen {
    size: (u32, u32),
    place: Place,
}

enum Place {
    Memory(Vec<u32>),
    Window(Overlay),
}

struct Overlay {
    window: HWND,
    pool: Pool,
    /// One for each thread of the pool.
    strips: Vec<Mutex<Dib>>,
}

impl Overlay {
    fn new(window: HWND, (width, _): (u32, u32)) -> Result<Self> {
        let margins = Margins {
            left: -1,
            right: -1,
            top: -1,
            bottom: -1,
        };
        unsafe {
            SetLayeredWindowAttributes(window, COLORREF(0), 255, LWA_ALPHA)?;
            let _ = DwmExtendFrameIntoClientArea(window, &margins);
        }
        let pool = Pool::new();
        let strips = strips(&pool, width)?;
        Ok(Self {
            window,
            pool,
            strips,
        })
    }
}

fn strips(pool: &Pool, width: u32) -> Result<Vec<Mutex<Dib>>> {
    let strip = |_| Dib::new(width, STRIP_ROWS).map(Mutex::new);
    let strips: Option<_> = (0..pool.size()).map(strip).collect();
    strips.ok_or(E_FAIL.into())
}

/// A strip is copied to the window.
impl Dib {
    /// Takes strips until none is left, draws them and copies them to the window.
    fn draw_all(
        &mut self,
        window: HWND,
        width: u32,
        rows: &Range<u32>,
        next: &AtomicU32,
        render: &(dyn Fn(&mut [u32], u32) + Sync),
    ) -> Result<()> {
        let target = unsafe { GetDC(Some(window)) };
        if target.is_invalid() {
            return Err(E_FAIL.into());
        }
        let mut result = Ok(());
        while result.is_ok() {
            let y = next.fetch_add(STRIP_ROWS, Ordering::Relaxed);
            if y >= rows.end {
                break;
            }
            let count = (rows.end - y).min(STRIP_ROWS);
            unsafe {
                let len = (width * count) as usize;
                render(slice::from_raw_parts_mut(self.pixels, len), y);
                let (w, h) = (width as i32, count as i32);
                result = BitBlt(target, 0, y as i32, w, h, Some(self.dc), 0, 0, SRCCOPY);
                // The next strip goes into the same memory.
                let _ = GdiFlush();
            }
        }
        unsafe { ReleaseDC(Some(window), target) };
        result
    }
}

impl Screen {
    pub fn new(window: Option<HWND>, size: (u32, u32)) -> Result<Self> {
        let place = match window {
            Some(window) => Place::Window(Overlay::new(window, size)?),
            None => Place::Memory(vec![0u32; size.0 as usize * size.1 as usize]),
        };
        Ok(Self { size, place })
    }

    pub fn size(&self) -> (u32, u32) {
        self.size
    }

    /// Waits for the next DWM composition refresh.
    pub fn wait(&self) {
        if matches!(self.place, Place::Window(_)) {
            unsafe {
                let _ = DwmFlush();
            }
        }
    }

    /// Draws `rows` and leaves the others as they are. `render` gets a buffer for
    /// the whole rows that start at a number.
    pub fn draw(
        &mut self,
        rows: Range<u32>,
        render: &(dyn Fn(&mut [u32], u32) + Sync),
    ) -> Result<()> {
        let width = self.size.0;
        if rows.is_empty() {
            return Ok(());
        }
        match &mut self.place {
            Place::Memory(pixels) => {
                let place = (rows.start * width) as usize..(rows.end * width) as usize;
                render(&mut pixels[place], rows.start);
                Ok(())
            }
            Place::Window(overlay) => {
                let window = overlay.window.0 as isize;
                let strips = &overlay.strips;
                let next = AtomicU32::new(rows.start);
                let failed = AtomicBool::new(false);
                overlay.pool.run(&|id| {
                    let mut strip = strips[id].lock().unwrap();
                    let copied = strip.draw_all(HWND(window as _), width, &rows, &next, render);
                    if copied.is_err() {
                        failed.store(true, Ordering::Relaxed);
                    }
                });
                if failed.into_inner() {
                    return Err(E_FAIL.into());
                }
                Ok(())
            }
        }
    }

    /// Copies the last frame out of memory (for unit tests).
    #[cfg(test)]
    pub fn read(&self) -> Result<Picture> {
        let (width, height) = self.size;
        let Place::Memory(pixels) = &self.place else {
            unreachable!("tests draw into memory");
        };
        Ok(Picture {
            width,
            height,
            pixels: pixels.clone(),
        })
    }
}
