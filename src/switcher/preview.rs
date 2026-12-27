//! Capture on a worker so GPU readback never delays the deck's animation.
use std::sync::mpsc::{self, Receiver, Sender, TrySendError};
use std::time::Duration;

use windows_live::Win32::Graphics::Direct3D11::*;
use windows_live::core::Result;

use super::{overlay::wake, render::Texture, windows::fit};
use crate::live_switcher::{draw::create_device, live::Live};

pub struct Preview {
    pub frames: Receiver<Texture>,
    _stop: Sender<()>,
}

impl Preview {
    pub fn start(id: isize, limit: (u32, u32), overlay: isize) -> Self {
        let (stop, stopped) = mpsc::channel();
        let (send, frames) = mpsc::sync_channel(1);
        std::thread::spawn(move || {
            let capture = || -> Result<()> {
                let (device, context) = create_device()?;
                let Some(mut live) = Live::start(&device, id)? else {
                    return Ok(());
                };
                let mut staging = None;
                while let Err(mpsc::RecvTimeoutError::Timeout) =
                    stopped.recv_timeout(Duration::from_millis(16))
                {
                    let Some(frame) = live.frame()? else {
                        continue;
                    };
                    let (width, height) = (frame.width, frame.height);
                    let size = (width, height);
                    if staging
                        .as_ref()
                        .is_none_or(|(previous, _)| *previous != size)
                    {
                        let mut shape = D3D11_TEXTURE2D_DESC::default();
                        unsafe { frame.source.GetDesc(&mut shape) };
                        shape.Usage = D3D11_USAGE_STAGING;
                        shape.BindFlags = 0;
                        shape.MiscFlags = 0;
                        shape.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
                        let mut copy = None;
                        unsafe { device.CreateTexture2D(&shape, None, Some(&mut copy))? };
                        staging = copy.map(|copy| (size, copy));
                    }
                    let Some((_, copy)) = &staging else { break };
                    let (w, h) = fit(size, limit);
                    let mut pixels = Vec::with_capacity((w * h) as usize);
                    unsafe {
                        context.CopyResource(copy, &frame.source);
                        let mut memory = D3D11_MAPPED_SUBRESOURCE::default();
                        context.Map(copy, 0, D3D11_MAP_READ, 0, Some(&mut memory))?;
                        for y in 0..h {
                            let row = memory
                                .pData
                                .cast::<u8>()
                                .add((y * height / h) as usize * memory.RowPitch as usize);
                            let row = std::slice::from_raw_parts(row.cast::<u32>(), width as usize);
                            pixels.extend((0..w).map(|x| row[(x * width / w) as usize]));
                        }
                        context.Unmap(copy, 0);
                    }
                    if let Some(texture) = Texture::new((w, h), &pixels, 0) {
                        match send.try_send(texture) {
                            Ok(()) => wake(overlay),
                            Err(TrySendError::Full(_)) => continue,
                            Err(TrySendError::Disconnected(_)) => break,
                        }
                    }
                }
                Ok(())
            };
            if let Err(e) = capture() {
                eprintln!("Switcher live preview unavailable: {e}");
            }
        });
        Self {
            frames,
            _stop: stop,
        }
    }
}
