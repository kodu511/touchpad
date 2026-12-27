//! The window switcher: a row of the open windows that the finger moves through.

pub(crate) mod draw;
pub(crate) mod live;
mod motion;
pub(crate) mod windows;

use std::{
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
        mpsc::{Receiver, RecvTimeoutError, Sender, channel, sync_channel},
    },
    thread,
    time::{Duration, Instant},
};

use windows_live::Win32::{
    System::{
        Com::{COINIT_MULTITHREADED, CoInitializeEx},
        WinRT::{RO_INIT_MULTITHREADED, RoInitialize, RoUninitialize},
    },
    UI::HiDpi::GetDpiForSystem,
};

use self::windows::{Desktop, Picture, Screenshot, Window};
use crate::live_switcher::motion::{
    Corners, Place, Row, arrange, card_size, mix, mix_corners, rectangle, settle,
};
use draw::{Card, Painter, Target, Texture};
use live::Live;

#[derive(Debug)]
enum Ask {
    Open,
    Step(i32),
    Pick,
    Cancel,
}

/// Sends ordered gesture events to the rendering thread.
pub struct Switcher {
    asks: Sender<Ask>,
}

impl Switcher {
    pub fn start() -> Self {
        let (asks, inbox) = channel();
        thread::spawn(move || run(&inbox));
        Self { asks }
    }

    pub fn open(&self) {
        let _ = self.asks.send(Ask::Open);
    }

    pub fn step(&self, direction: i32) {
        let _ = self.asks.send(Ask::Step(direction));
    }

    pub fn pick(&self) {
        let _ = self.asks.send(Ask::Pick);
    }

    pub fn cancel(&self) {
        let _ = self.asks.send(Ask::Cancel);
    }
}
fn run(asks: &Receiver<Ask>) {
    // The switcher uses WinRT for live frames and COM for the Windows shell.
    let initialized = unsafe { RoInitialize(RO_INIT_MULTITHREADED) }.is_ok();
    run_switcher(asks);
    if initialized {
        unsafe { RoUninitialize() };
    }
}

fn run_switcher(asks: &Receiver<Ask>) {
    // Made ahead, so that the first press opens the switcher at once.
    let mut painter = Painter::new()
        .inspect_err(|e| eprintln!("switcher: {e}"))
        .ok();
    let mut previews = Vec::new();
    let mut pending = Vec::new();
    while !pending.is_empty() || wait_for_open(asks, &mut previews, painter.as_ref()) {
        if painter.is_none() {
            painter = Painter::new()
                .inspect_err(|e| eprintln!("switcher: {e}"))
                .ok();
        }
        if let Some(ready) = &painter {
            if let Err(e) = show(ready, asks, &mut pending, &mut previews) {
                eprintln!("switcher: {e}");
                previews.clear();
                painter = None; // the graphics driver may have restarted
            } else {
                ready.idle();
            }
        }
    }
}

/// Sleep until the next use. While there are saved pictures, also release closed
/// windows even if the user never opens the switcher again.
fn wait_for_open(
    asks: &Receiver<Ask>,
    previews: &mut Vec<Preview>,
    painter: Option<&Painter>,
) -> bool {
    loop {
        let next = if previews.is_empty() {
            asks.recv().map_err(|_| RecvTimeoutError::Disconnected)
        } else {
            asks.recv_timeout(Duration::from_millis(500))
        };
        match next {
            Ok(Ask::Open) => return true,
            Ok(_) => continue, // came just after the switcher closed
            Err(RecvTimeoutError::Disconnected) => return false,
            Err(RecvTimeoutError::Timeout) => {
                let count = previews.len();
                previews.retain(|p| windows::owner(p.id) == Some(p.owner));
                if previews.len() != count
                    && let Some(painter) = painter
                {
                    painter.idle();
                }
            }
        }
    }
}

/// One picture per open window. Match the owner too, since Windows can reuse a handle.
struct Preview {
    id: isize,
    owner: (u32, u32),
    picture: Texture,
}

fn take_preview(previews: &mut Vec<Preview>, window: &Window) -> Option<Texture> {
    let index = previews
        .iter()
        .position(|p| p.id == window.id && p.owner == window.owner)?;
    Some(previews.swap_remove(index).picture)
}

#[cfg(test)]
#[test]
fn minimized_preview() {
    let painter = Painter::new().unwrap();
    let mut window = Window {
        id: 1,
        owner: (12, 14),
        title: String::from("Test"),
        minimized: false,
        maximized: false,
        area: windows::Area::default(),
    };
    let screen = windows::Area {
        left: -100,
        top: 0,
        width: 1920,
        height: 1080,
    };
    let front = windows::Area {
        left: 0,
        top: 0,
        width: 1600,
        height: 900,
    };
    let (_, picture) = painter
        .screen(screen, &vec![255; 1920 * 1080 * 4], Some(front))
        .unwrap();
    let picture = picture.unwrap();
    assert_eq!([picture.width, picture.height], [1600.0, 900.0]);
    let mut previews = Vec::new();
    assert!(take_preview(&mut previews, &window).is_none());
    // Twelve windows exceed the former 16 MiB limit.
    let other_pictures = (2..=12).map(|_| {
        painter
            .upload(&Picture {
                width: 960,
                height: 540,
                pixels: vec![255; 960 * 540 * 4],
            })
            .unwrap()
    });
    let items = std::iter::once(picture)
        .chain(other_pictures)
        .zip(1..)
        .map(|(picture, id)| Item {
            window: Window {
                id,
                ..window.clone()
            },
            size: [800.0, 450.0],
            picture: Some(picture),
            since: None,
            icon: None,
            title: None,
        })
        .collect();
    remember(items, &mut previews);
    window.minimized = true;
    assert!(windows::photograph(&window).is_none());
    assert!(
        take_preview(
            &mut previews,
            &Window {
                owner: (15, 16),
                ..window.clone()
            }
        )
        .is_none()
    );
    let saved = take_preview(&mut previews, &window).unwrap();
    assert_eq!([saved.width, saved.height], [1600.0, 900.0]);
    for id in (2..=12).rev() {
        window.id = id;
        assert!(take_preview(&mut previews, &window).is_some());
    }
}

#[test]
fn closed_window_releases_only_its_preview_while_idle() {
    let painter = Painter::new().unwrap();
    let area = windows::Area {
        width: 32,
        height: 32,
        ..Default::default()
    };
    let still_open = Target::new(&painter, area).unwrap();
    let closing = Target::new(&painter, area).unwrap();
    let mut previews = [still_open.id(), closing.id()]
        .into_iter()
        .map(|id| Preview {
            id,
            owner: windows::owner(id).unwrap(),
            picture: painter
                .upload(&Picture {
                    width: 1,
                    height: 1,
                    pixels: vec![255; 4],
                })
                .unwrap(),
        })
        .collect();
    drop(closing);
    let (send, asks) = channel();
    let wake = thread::spawn(move || {
        thread::sleep(Duration::from_millis(750));
        send.send(Ask::Open).unwrap();
    });
    assert!(wait_for_open(&asks, &mut previews, Some(&painter)));
    wake.join().unwrap();
    assert_eq!(previews.len(), 1);
    assert_eq!(previews[0].id, still_open.id());
}

fn remember(items: Vec<Item>, previews: &mut Vec<Preview>) {
    for item in items {
        let Some(picture) = item.picture else {
            continue;
        };
        previews.push(Preview {
            id: item.window.id,
            owner: item.window.owner,
            picture,
        });
    }
}

/// A window in the row.
struct Item {
    window: Window,
    size: [f32; 2],
    picture: Option<Texture>,
    /// When the picture arrived. It fades in over the icon.
    since: Option<Instant>,
    icon: Option<Texture>,
    title: Option<Texture>,
}

enum Found {
    Icon(Picture),
    Title(Picture),
    Photo(windows::Photo),
}

/// How long the camera's shutter stays open. Longer gives more blur.
const SHUTTER: f32 = 0.017;
/// The switcher closes by itself after this long without a move.
const UNUSED: Duration = Duration::from_secs(20);

/// How long picking takes, and when the fade into the real window starts, in seconds.
const CLOSING: f32 = 0.34;
const FADE_FROM: f32 = 0.22;

/// Gets pictures, icons and titles on other threads, nearest window first.
fn gather(
    windows: &[Window],
    have_first: bool,
    scale: f32,
    widest: i32,
) -> Receiver<(usize, Found)> {
    // A burst of captures must not queue a full-sized bitmap for every open window.
    let (send, found) = sync_channel(2);
    let windows: Arc<[Window]> = windows.into();
    let small = |size: f32| (size * scale) as i32;
    let (icon_size, title_size) = (small(96.0), small(19.0));
    {
        let (send, windows) = (send.clone(), windows.clone());
        thread::spawn(move || {
            for (i, window) in windows.iter().enumerate() {
                if let Some(title) = windows::write(&window.title, title_size, widest) {
                    let _ = send.send((i, Found::Title(title)));
                }
            }
            let _ = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
            for (i, window) in windows.iter().enumerate() {
                if let Some(icon) = windows::icon(window, icon_size) {
                    let _ = send.send((i, Found::Icon(icon)));
                }
            }
        });
    }
    let next = Arc::new(AtomicUsize::new(usize::from(have_first)));
    // Several at once, so that one slow program does not hold up the rest.
    for _ in 0..3 {
        let (send, windows, next) = (send.clone(), windows.clone(), next.clone());
        thread::spawn(move || {
            while let Some((i, window)) = {
                let i = next.fetch_add(1, Ordering::Relaxed);
                windows.get(i).map(|w| (i, w))
            } {
                if let Some(photo) = windows::photograph(window)
                    && send.send((i, Found::Photo(photo))).is_err()
                {
                    return; // the switcher closed
                }
            }
        });
    }
    found
}

/// The end of the switcher: which window grows back to its real place.
struct Closing {
    at: Instant,
    to: Option<i32>,
}

fn show(
    painter: &Painter,
    asks: &Receiver<Ask>,
    pending: &mut Vec<Ask>,
    previews: &mut Vec<Preview>,
) -> Result<(), String> {
    let queued = std::mem::take(pending);
    let text = |e: ::windows_live::core::Error| e.to_string();
    let pressed = Instant::now();
    let Desktop {
        windows,
        in_front,
        screen,
    } = windows::look();
    // A window can temporarily disappear from the row, for example on another desktop.
    previews.retain(|p| windows::owner(p.id) == Some(p.owner));
    if windows.is_empty() {
        eprintln!("switcher: no windows are open");
        return Ok(());
    }
    let shot = Screenshot::take(screen).ok_or("could not copy the screen")?;
    let front = (in_front && windows[0].area.is_inside(&screen, 1)).then_some(windows[0].area);
    let (behind, first) = painter.screen(screen, shot.pixels(), front).map_err(text)?;
    drop(shot);
    let mut target = Target::new(painter, screen).map_err(text)?;
    let size = target.size;
    let scale = unsafe { GetDpiForSystem() } as f32 / 96.0;

    let found = gather(&windows, first.is_some(), scale, (size[0] * 0.45) as i32);
    let mut items: Vec<Item> = windows
        .into_iter()
        .map(|window| Item {
            size: card_size([window.area.width as f32, window.area.height as f32], size),
            picture: take_preview(previews, &window),
            window,
            since: None,
            icon: None,
            title: None,
        })
        .collect();
    if let Some(first) = first {
        items[0].picture = Some(first);
    }
    let sizes: Vec<_> = items.iter().map(|i| i.size).collect();
    let mut live: Option<Live> = None;
    let mut live_frames = 0;

    let mut row = Row::new(items.len());
    let start = Instant::now();
    let (mut now, mut last_used) = (start, start);
    let mut closing: Option<Closing> = None;
    let mut previous = [None; motion::VISIBLE_SLOTS];
    let (mut frames, mut slow) = (0, 0);
    let mut queued = queued.into_iter();
    loop {
        #[cfg(feature = "simulate")]
        let asks_now = queued
            .by_ref()
            .chain(asks.try_iter())
            .filter(|_| !films())
            .chain(script(frames));
        #[cfg(not(feature = "simulate"))]
        let asks_now = queued.by_ref().chain(asks.try_iter());
        for ask in asks_now {
            last_used = now;
            match ask {
                _ if closing.is_some() => {
                    // Reopen only if the next gesture is still held at teardown.
                    match ask {
                        Ask::Open => pending.push(ask),
                        Ask::Step(_) if !pending.is_empty() => pending.push(ask),
                        Ask::Pick | Ask::Cancel => pending.clear(),
                        _ => {}
                    }
                }
                Ask::Open => {}
                Ask::Step(direction) => row.step(direction),
                Ask::Pick => {
                    live = None;
                    let chosen = row.chosen();
                    let window = &items[chosen].window;
                    // It comes to the front behind the switcher, so it is there when the switcher is gone.
                    let done = windows::bring_to_front(window);
                    eprintln!(
                        "switcher: chose {} of {}, in front: {done}",
                        chosen + 1,
                        items.len()
                    );
                    closing = Some(Closing {
                        at: now,
                        to: Some(row.target),
                    });
                }
                Ask::Cancel => closing = Some(cancel(&mut row, in_front, now)),
            }
        }
        if (target.clicked() || now - last_used > UNUSED) && closing.is_none() {
            closing = Some(cancel(&mut row, in_front, now));
        }
        // One at a time, as a large picture takes a good part of a frame.
        if let Ok((i, found)) = found.try_recv() {
            let item = &mut items[i];
            match found {
                Found::Icon(p) => item.icon = painter.upload(&p).ok(),
                Found::Title(p) => item.title = painter.upload(&p).ok(),
                Found::Photo(_) if i == 0 && live_frames > 0 => {}
                Found::Photo(p) => {
                    let first = item.picture.is_none();
                    if painter.photo(&p, &mut item.picture).is_ok() && first {
                        item.since = Some(now);
                    }
                }
            }
        }
        if closing.is_some() {
            live = None;
        } else if let Some(source) = &mut live {
            match source.update(painter, &mut items[0].picture) {
                Ok(true) => live_frames += 1,
                Ok(false) => {}
                Err(e) => {
                    eprintln!("switcher: live preview stopped: {e}");
                    live = None;
                }
            }
        }

        let before = now;
        now = next_frame(before);
        let passed = (now - before).as_secs_f32();
        frames += 1;
        slow += i32::from(passed > 0.025);
        // After a hiccup the row goes on from where it was, instead of jumping.
        let passed = passed.clamp(0.0005, 0.05);
        row.advance(passed);

        let opened = settle((now - start).as_secs_f32(), 15.0);
        let ending = closing.as_ref().map_or(0.0, |c| (now - c.at).as_secs_f32());
        let closed = if closing.is_some() {
            settle(ending, 21.0)
        } else {
            0.0
        };
        let scene = Scene {
            painter,
            target: &target,
            screen: [screen.left as f32, screen.top as f32],
            scale,
            now,
            opened,
            closed,
            to: closing.as_ref().and_then(|c| c.to),
            shutter: (SHUTTER / passed).min(1.3),
        };
        painter.backdrop(&target, &behind, opened * (1.0 - closed));
        scene.draw(&items, arrange(&sizes, row.at, size), &mut previous);
        if ending > FADE_FROM {
            target.fade(((CLOSING - ending) / (CLOSING - FADE_FROM)).clamp(0.0, 1.0));
        }
        #[cfg(feature = "simulate")]
        save_frame(&target, painter, frames);
        target.present().map_err(text)?;
        if frames == 1 {
            eprintln!(
                "switcher: opened with {} windows after {} ms",
                items.len(),
                pressed.elapsed().as_millis()
            );
            // Show the desktop crop before Windows initializes the capture session.
            if closing.is_none() && in_front && !items[0].window.minimized {
                live = Live::start(&painter.device, items[0].window.id)
                    .inspect_err(|e| eprintln!("switcher: live preview unavailable: {e}"))
                    .ok()
                    .flatten();
            }
        }
        if ending >= CLOSING {
            eprintln!(
                "switcher: closed, {slow} of {frames} frames were slow, {live_frames} live frames, {} pictures, {} icons, {} titles, fades: {}",
                items.iter().filter(|i| i.picture.is_some()).count(),
                items.iter().filter(|i| i.icon.is_some()).count(),
                items.iter().filter(|i| i.title.is_some()).count(),
                target.can_fade()
            );
            remember(items, previews);
            return Ok(());
        }
    }
}

fn cancel(row: &mut Row, in_front: bool, now: Instant) -> Closing {
    eprintln!("switcher: canceled");
    row.return_to_front();
    Closing {
        at: now,
        to: in_front.then_some(row.target),
    }
}

#[cfg(not(feature = "simulate"))]
fn next_frame(before: Instant) -> Instant {
    // The screen sets the pace. This is for when it does not, such as while it is off.
    if before.elapsed() < Duration::from_millis(2) {
        thread::sleep(Duration::from_millis(3));
    }
    Instant::now()
}

/// Opens the switcher, moves through it and goes back, without touching anything else on the PC.
#[cfg(feature = "simulate")]
pub fn try_out() {
    let switcher = Switcher::start();
    let wait = |ms| thread::sleep(Duration::from_millis(ms));
    wait(1500);
    switcher.open();
    wait(1200);
    for direction in [-1, 1, 1, 1, -1] {
        switcher.step(direction);
        wait(450);
    }
    switcher.cancel();
    wait(600);
}

#[cfg(feature = "simulate")]
fn films() -> bool {
    std::env::var_os("JOYSHIFT_FRAMES").is_some()
}

/// While frames are saved, moves happen at fixed frames.
#[cfg(feature = "simulate")]
fn script(frame: i32) -> Option<Ask> {
    match frame {
        30 | 62 | 70 => Some(Ask::Step(1)),
        92 => Some(Ask::Step(-1)),
        122 => Some(Ask::Pick),
        _ => None,
    }
    .filter(|_| films())
}

/// With JOYSHIFT_FRAMES set, every frame counts as a 60th of a second, however long it took.
#[cfg(feature = "simulate")]
fn next_frame(before: Instant) -> Instant {
    if films() {
        before + Duration::from_micros(16_667)
    } else {
        Instant::now()
    }
}

/// Saves what is drawn as raw pixels in the folder that JOYSHIFT_FRAMES names.
#[cfg(feature = "simulate")]
fn save_frame(target: &Target, painter: &Painter, number: i32) {
    if let Some(folder) = std::env::var_os("JOYSHIFT_FRAMES") {
        let picture = target.read_back(painter).expect("the frame can be read");
        let name = format!("{number:04}-{}x{}.bgra", picture.width, picture.height);
        std::fs::write(std::path::Path::new(&folder).join(name), picture.pixels)
            .expect("the frame can be saved");
    }
}

/// Everything that is the same for all windows in one frame.
struct Scene<'a> {
    painter: &'a Painter,
    target: &'a Target,
    /// The top left of the screen on the desktop.
    screen: [f32; 2],
    scale: f32,
    now: Instant,
    opened: f32,
    closed: f32,
    to: Option<i32>,
    /// How much of the movement since the last frame the camera sees.
    shutter: f32,
}

impl Scene<'_> {
    fn draw(
        &self,
        items: &[Item],
        mut places: Vec<Place>,
        previous: &mut [Option<(i32, Corners)>; motion::VISIBLE_SLOTS],
    ) {
        // Draw the destination last, then prioritize cards nearest the center.
        places.sort_by(|a, b| {
            (self.to == Some(a.slot))
                .cmp(&(self.to == Some(b.slot)))
                .then_with(|| b.offset.abs().total_cmp(&a.offset.abs()))
        });
        for place in places {
            let history =
                &mut previous[place.slot.rem_euclid(motion::VISIBLE_SLOTS as i32) as usize];
            self.item(&items[place.index], place, history);
        }
    }

    fn item(&self, item: &Item, place: Place, history: &mut Option<(i32, Corners)>) {
        let [width, _] = self.target.size;
        let area = item.window.area;
        let real = rectangle(
            area.left as f32 - self.screen[0],
            area.top as f32 - self.screen[1],
            area.width as f32,
            area.height as f32,
        );
        let side = place.offset.clamp(-1.0, 1.0);
        // The window in front shrinks into the row. The others come in from the side.
        let opened = self.opened;
        let shrinks = place.slot == 0
            && !item.window.minimized
            && item.picture.is_some()
            && item.since.is_none();
        let (mut corners, mut alpha) = if shrinks {
            (mix_corners(real, place.corners, opened), place.alpha)
        } else {
            let away = (1.0 - opened) * width * 0.16;
            (slide_by(place.corners, away), place.alpha * opened)
        };
        let mut row_part = opened;
        if self.closed > 0.0 {
            row_part *= 1.0 - self.closed;
            if self.to == Some(place.slot) {
                corners = mix_corners(corners, real, self.closed);
                alpha = mix(alpha, 1.0, self.closed);
            } else {
                corners = slide_by(corners, side * self.closed * width * 0.12);
                alpha *= (1.0 - self.closed * 1.4).max(0.0);
            }
        }
        let last = history
            .replace((place.slot, corners))
            .filter(|(slot, _)| *slot == place.slot)
            .map_or(corners, |(_, before)| before);
        if alpha <= 0.002 {
            return;
        }
        // The selected window should be readable throughout the zoom. Blending
        // its previous positions smears the text until the fade is almost over.
        let before = if self.closed > 0.0 && self.to == Some(place.slot) {
            corners
        } else {
            mix_corners(corners, last, self.shutter)
        };
        // Maximized windows have square corners.
        let radius = if item.window.maximized {
            8.0 * row_part
        } else {
            8.0
        } * self.scale;
        // How wide the card really is now, for its corners and edge.
        let wide = |c: &Corners| {
            (
                (c[1][0] - c[0][0]).abs(),
                (c[3][1] - c[0][1]).abs().max((c[2][1] - c[1][1]).abs()),
            )
        };
        let (w, h) = if self.closed > 0.0 || shrinks {
            wide(&corners)
        } else {
            (item.size[0], item.size[1])
        };
        let card = Card {
            corners,
            before,
            size: [w.max(1.0), h.max(1.0)],
            radius,
            alpha,
            // The windows at the sides step back a little.
            light: mix(1.0, mix(0.6, 1.0, place.near), row_part),
            edge: 0.16 * place.near * row_part,
            texture: None,
        };
        let painter = self.painter;
        painter.shadow(
            self.target,
            &Card {
                alpha: alpha * row_part.max(0.3),
                ..card
            },
            mix(30.0, 56.0, place.near) * self.scale,
        );
        let shown = item
            .since
            .map_or(1.0, |since| settle((self.now - since).as_secs_f32(), 22.0));
        if item.picture.is_none() || shown < 0.99 {
            painter.card(self.target, &card);
            if let Some(icon) = &item.icon {
                painter.card(self.target, &self.on_card(&card, icon));
            }
        }
        if let Some(picture) = &item.picture {
            painter.card(
                self.target,
                &Card {
                    alpha: alpha * shown,
                    texture: Some(picture),
                    ..card
                },
            );
        }
        self.title(item, &card, place.near * place.near * row_part);
    }

    /// The icon in the middle of a window that has no picture.
    fn on_card<'a>(&self, card: &Card, icon: &'a Texture) -> Card<'a> {
        let part =
            [icon.width / card.size[0], icon.height / card.size[1]].map(|p| p.min(0.5) / 2.0);
        let inside = |c: &Corners| -> Corners {
            let at = |u: f32, v: f32| {
                let (top, bottom) = (mix_point(c[0], c[1], u), mix_point(c[3], c[2], u));
                mix_point(top, bottom, v)
            };
            let [u, v] = part;
            [
                at(0.5 - u, 0.5 - v),
                at(0.5 + u, 0.5 - v),
                at(0.5 + u, 0.5 + v),
                at(0.5 - u, 0.5 + v),
            ]
        };
        Card {
            corners: inside(&card.corners),
            before: inside(&card.before),
            size: [icon.width, icon.height],
            radius: 0.0,
            alpha: card.alpha,
            light: card.light,
            edge: 0.0,
            texture: Some(icon),
        }
    }

    /// The icon and the title below the window in the middle.
    fn title(&self, item: &Item, card: &Card, alpha: f32) {
        let Some(title) = &item.title else { return };
        let middle = |c: &Corners| (c[0][0] + c[1][0] + c[2][0] + c[3][0]) / 4.0;
        let (now, before) = (middle(&card.corners), middle(&card.before));
        let icon = if item.icon.is_some() {
            24.0 * self.scale
        } else {
            0.0
        };
        let gap = icon * 0.42;
        // Whole pixels keep letters sharp while the row rests.
        let left = (now - (icon + gap + title.width) / 2.0).round();
        let line = (card.corners[3][1].max(card.corners[2][1]) + 34.0 * self.scale).round();
        let put = |x: f32, w: f32, h: f32, texture| {
            let corners = rectangle(x, (line - h / 2.0).round(), w, h);
            self.painter.card(
                self.target,
                &Card {
                    corners,
                    before: slide_by(corners, before - now),
                    size: [w, h],
                    radius: 0.0,
                    alpha,
                    light: 1.0,
                    edge: 0.0,
                    texture: Some(texture),
                },
            );
        };
        if let Some(picture) = &item.icon {
            put(left, icon, icon, picture);
        }
        put(left + icon + gap, title.width, title.height, title);
    }
}

fn slide_by(c: Corners, by: f32) -> Corners {
    c.map(|[x, y]| [x + by, y])
}

fn mix_point(a: [f32; 2], b: [f32; 2], t: f32) -> [f32; 2] {
    [mix(a[0], b[0], t), mix(a[1], b[1], t)]
}
