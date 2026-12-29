//! Applies slides to a level such as volume, on a separate thread.

use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::Instant;

use windows::Win32::Foundation::E_NOTIMPL;
use windows::core::Result;

/// A level that Windows controls, from 0.0 to 1.0.
pub trait Level {
    fn get(&mut self) -> Result<f64>;
    fn set(&mut self, level: f64) -> Result<()>;
    /// Switches the sound off or back on, and returns whether it is off now.
    /// Only the volume can do that.
    fn toggle_mute(&mut self) -> Result<bool> {
        Err(E_NOTIMPL.into())
    }
    /// Whether the sound is off. Only the volume can be.
    fn is_muted(&mut self) -> Result<bool> {
        Ok(false)
    }
    /// Switches the sound on if it is off.
    fn unmute(&mut self) -> Result<()> {
        Ok(())
    }
}

/// Movement the worker has not applied yet.
#[derive(Default)]
struct Pending {
    begin: bool,
    delta: f64,
    since: Option<Instant>,
    /// Taps that switch the sound off or back on.
    mutes: u32,
}

/// Sends slides to a worker thread, so a slow device never delays touch input.
/// Movement adds up while the device is busy, and the worker applies the total.
pub struct Slider {
    shared: Arc<(Mutex<Pending>, Condvar)>,
}

impl Slider {
    pub fn spawn<L: Level>(
        name: &'static str,
        open: impl Fn() -> Result<L> + Send + 'static,
        show: impl Fn(f64) + Send + 'static,
    ) -> Self {
        let shared = Arc::new((Mutex::new(Pending::default()), Condvar::new()));
        let worker = shared.clone();
        thread::spawn(move || run(name, open, show, &worker));
        Self { shared }
    }

    /// Starts a slide from the device's current level.
    pub fn begin(&self) {
        self.shared.0.lock().unwrap().begin = true;
        self.shared.1.notify_one();
    }

    /// Switches the sound off or back on. The bar then shows 0% or the level.
    pub fn toggle_mute(&self) {
        self.shared.0.lock().unwrap().mutes += 1;
        self.shared.1.notify_one();
    }

    pub fn add(&self, delta: f64, received: Instant) {
        let mut pending = self.shared.0.lock().unwrap();
        pending.delta += delta;
        pending.since.get_or_insert(received);
        self.shared.1.notify_one();
    }
}

fn run<L: Level>(
    name: &str,
    open: impl Fn() -> Result<L>,
    show: impl Fn(f64),
    shared: &(Mutex<Pending>, Condvar),
) {
    // Opening the device now makes the first slide faster. A failure here is
    // not reported, because the next slide tries again.
    let mut current = open().ok().map(|device| (device, 0.0));
    loop {
        let pending = {
            let guard = shared.0.lock().unwrap();
            let mut guard = shared
                .1
                .wait_while(guard, |p| !p.begin && p.since.is_none() && p.mutes == 0)
                .unwrap();
            std::mem::take(&mut *guard)
        };
        if pending.begin || pending.mutes > 0 {
            current = start(current.take().map(|(device, _)| device), &open)
                .inspect_err(|e| eprintln!("{name} is not available: {e}"))
                .ok();
        }
        // Without a device, movement is dropped until the next slide.
        let Some((device, level)) = &mut current else {
            continue;
        };
        if pending.mutes > 0 {
            match mute(device, pending.mutes) {
                Ok(muted) => {
                    println!("{name} {}", if muted { "muted" } else { "not muted" });
                    show(if muted { 0.0 } else { *level });
                }
                Err(e) => eprintln!("{name} failed: {e}"),
            }
            // Only a slide shows the level after this.
            if !pending.begin && pending.since.is_none() {
                continue;
            }
        }
        match apply(device, level, pending.delta) {
            Ok(true) => {
                let ms = pending
                    .since
                    .map_or(0.0, |t| t.elapsed().as_secs_f64() * 1000.0);
                println!("{name} {:.0}% ({ms:.1} ms)", *level * 100.0);
            }
            Ok(false) => {}
            Err(e) => eprintln!("{name} failed: {e}"),
        }
        let muted = device.is_muted().unwrap_or_else(|e| {
            eprintln!("{name} failed: {e}");
            false
        });
        show(if muted { 0.0 } else { *level });
    }
}

/// Reads the current level. A device that stopped working, such as a screen
/// that was turned off and on, is opened again.
fn start<L: Level>(device: Option<L>, open: &impl Fn() -> Result<L>) -> Result<(L, f64)> {
    if let Some(mut device) = device
        && let Ok(level) = device.get()
    {
        return Ok((device, level));
    }
    let mut device = open()?;
    let level = device.get()?;
    Ok((device, level))
}

/// Applies each tap, and returns whether the sound is off now.
fn mute(device: &mut impl Level, times: u32) -> Result<bool> {
    let mut muted = false;
    for _ in 0..times {
        muted = device.toggle_mute()?;
    }
    Ok(muted)
}

/// Returns whether the level changed.
fn apply(device: &mut impl Level, level: &mut f64, delta: f64) -> Result<bool> {
    let next = (*level + delta).clamp(0.0, 1.0);
    let changed = next != *level;
    if changed {
        device.set(next)?;
        *level = next;
    }
    // Sliding up brings the sound back, also when the level is at its limit.
    if delta > 0.0 {
        device.unmute()?;
    }
    Ok(changed)
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;
    use std::time::Duration;

    use windows::Win32::Foundation::E_FAIL;

    use super::*;

    /// `NAN` stands for a device that stopped working.
    struct Fake(f64);

    impl Level for Fake {
        fn get(&mut self) -> Result<f64> {
            if self.0.is_nan() {
                return Err(E_FAIL.into());
            }
            Ok(self.0)
        }
        fn set(&mut self, level: f64) -> Result<()> {
            self.0 = level;
            Ok(())
        }
    }

    #[test]
    fn a_slide_continues_from_the_current_level() {
        let (mut device, mut level) = start(Some(Fake(0.5)), &|| Ok(Fake(0.0))).unwrap();
        assert!(!apply(&mut device, &mut level, 0.0).unwrap());
        assert!(apply(&mut device, &mut level, 0.25).unwrap());
        assert_eq!(device.0, 0.75);
    }

    #[test]
    fn sliding_back_from_a_limit_responds_at_once() {
        let mut device = Fake(0.9);
        let mut level = 0.9;
        apply(&mut device, &mut level, 0.5).unwrap();
        assert_eq!(device.0, 1.0);
        apply(&mut device, &mut level, -0.25).unwrap();
        assert_eq!(device.0, 0.75);
    }

    struct Speaker {
        level: f64,
        muted: bool,
    }

    impl Level for Speaker {
        fn get(&mut self) -> Result<f64> {
            Ok(self.level)
        }
        fn set(&mut self, level: f64) -> Result<()> {
            self.level = level;
            Ok(())
        }
        fn toggle_mute(&mut self) -> Result<bool> {
            self.muted = !self.muted;
            Ok(self.muted)
        }
        fn is_muted(&mut self) -> Result<bool> {
            Ok(self.muted)
        }
        fn unmute(&mut self) -> Result<()> {
            self.muted = false;
            Ok(())
        }
    }

    #[test]
    fn sliding_up_switches_the_sound_on_even_at_the_limit() {
        for (start, delta, muted) in [(0.5, -0.25, true), (0.5, 0.25, false), (1.0, 0.25, false)] {
            let mut device = Speaker {
                level: start,
                muted: true,
            };
            let mut level = start;
            apply(&mut device, &mut level, delta).unwrap();
            assert_eq!(device.muted, muted, "from {start} by {delta}");
        }
    }

    #[test]
    fn a_slide_while_muted_shows_nothing_until_it_goes_up() {
        let (sender, receiver) = mpsc::channel();
        let show = move |level| sender.send(level).unwrap();
        let open = || {
            Ok(Speaker {
                level: 0.5,
                muted: true,
            })
        };
        let slider = Slider::spawn("volume", open, show);
        let shown = || receiver.recv_timeout(Duration::from_secs(5)).unwrap();
        slider.begin();
        assert_eq!(shown(), 0.0);
        slider.add(-0.25, Instant::now());
        assert_eq!(shown(), 0.0);
        slider.add(0.5, Instant::now());
        assert_eq!(shown(), 0.75);
    }

    #[test]
    fn muting_shows_nothing_left_and_unmuting_shows_the_level() {
        let (sender, receiver) = mpsc::channel();
        let show = move |level| sender.send(level).unwrap();
        let open = || {
            Ok(Speaker {
                level: 0.4,
                muted: false,
            })
        };
        let slider = Slider::spawn("volume", open, show);
        let shown = || receiver.recv_timeout(Duration::from_secs(5)).unwrap();
        for expected in [0.0, 0.4, 0.0] {
            slider.toggle_mute();
            assert_eq!(shown(), expected);
        }
        // Every tap counts, also two that arrive while the device is busy.
        slider.toggle_mute();
        slider.toggle_mute();
        let mut last = shown();
        while let Ok(level) = receiver.recv_timeout(Duration::from_millis(200)) {
            last = level;
        }
        assert_eq!(last, 0.0);
    }

    #[test]
    fn a_broken_device_is_opened_again() {
        let broken = Fake(f64::NAN);
        let (device, level) = start(Some(broken), &|| Ok(Fake(0.3))).unwrap();
        assert_eq!((device.0, level), (0.3, 0.3));
    }
}
