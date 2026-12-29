//! Keeps the card of the window in front moving while the deck is open, by taking
//! new pictures of it on a worker thread. These are the same pictures as those of
//! the other cards, because a Direct3D device alone takes more memory than the
//! whole deck may.

use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
use std::thread;
use std::time::Duration;

use super::overlay::wake;
use super::render::Texture;
use super::windows::{self as open, Window};

/// The rest between two pictures, which each take 20 to 35 ms.
const PAUSE: Duration = Duration::from_millis(40);

pub enum Live {
    Picture(Texture),
    /// The window now keeps its content from screen capture, so no older picture
    /// of it may stay on the screen.
    Protected,
}

pub struct Preview {
    pub frames: Receiver<Live>,
    /// Asks for the next picture, so only one is ever on its way. Dropping it
    /// ends the thread.
    next: Sender<()>,
}

impl Preview {
    pub fn start(window: Window, limit: (u32, u32), overlay: isize) -> Self {
        let (next, asked) = mpsc::channel();
        let (send, frames) = mpsc::sync_channel(1);
        thread::spawn(move || {
            loop {
                thread::sleep(PAUSE);
                let frame = if open::can_capture(window.handle) {
                    open::picture(&window, limit, |w, h, pixels| {
                        Texture::new((w, h), pixels, 0)
                    })
                    .flatten()
                    .map(Live::Picture)
                } else {
                    Some(Live::Protected)
                };
                let Some(frame) = frame else {
                    // A window that hangs gives no picture for now.
                    if asked.try_recv() == Err(TryRecvError::Disconnected) {
                        return;
                    }
                    continue;
                };
                if send.send(frame).is_err() {
                    return;
                }
                wake(overlay);
                if asked.recv().is_err() {
                    return;
                }
            }
        });
        Self { frames, next }
    }

    pub fn next(&self) {
        let _ = self.next.send(());
    }
}
