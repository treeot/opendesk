//! Windows desktop capture used by the SYSTEM-launched host.
//!
//! Windows Graphics Capture is tied to the interactive user's desktop. A
//! service-launched process must instead capture the desktop currently owned
//! by the input desktop. GDI's desktop DC follows that desktop, including
//! Winlogon and consent/UAC desktops, when the process is running in the
//! active console session.

use super::ScreenCapturer;
use crate::encode::{PixelFormat, RawFrame};
use protocol::control::MonitorInfo;
use std::time::Duration;
use windows::Win32::Graphics::Gdi::{
    BitBlt, CreateCompatibleBitmap, CreateCompatibleDC, DeleteDC, DeleteObject, GetDC, GetDIBits,
    GetDeviceCaps, ReleaseDC, SelectObject, BITMAPINFO, BITMAPINFOHEADER, BI_RGB, DIB_RGB_COLORS,
    HORZRES, SRCCOPY, VERTRES,
};

pub struct SecureDesktopCapturer {
    width: u16,
    height: u16,
    monitor: MonitorInfo,
    /// Pixels of the last frame handed out, to skip unchanged captures.
    last: Vec<u8>,
    /// Reused capture buffer.
    scratch: Vec<u8>,
}

impl SecureDesktopCapturer {
    pub fn new() -> Option<Self> {
        let dc = unsafe { GetDC(None) };
        if dc.is_invalid() {
            return None;
        }
        let width = unsafe { GetDeviceCaps(Some(dc), HORZRES) };
        let height = unsafe { GetDeviceCaps(Some(dc), VERTRES) };
        unsafe { ReleaseDC(None, dc) };
        let width = u16::try_from(width).ok()?;
        let height = u16::try_from(height).ok()?;
        (width > 0 && height > 0).then(|| Self {
            width,
            height,
            monitor: MonitorInfo {
                id: 0,
                name: "Windows desktop".into(),
                width: u32::from(width),
                height: u32::from(height),
                is_primary: true,
                is_virtual: false,
            },
            last: Vec::new(),
            scratch: Vec::new(),
        })
    }

    /// Grabs the desktop; `None` on failure or when nothing changed since
    /// the last frame (GDI has no change notification).
    fn capture(&mut self) -> Option<RawFrame> {
        let width = i32::from(self.width);
        let height = i32::from(self.height);
        unsafe {
            let source = GetDC(None);
            if source.is_invalid() {
                return None;
            }
            let memory = CreateCompatibleDC(Some(source));
            if memory.is_invalid() {
                ReleaseDC(None, source);
                return None;
            }
            let bitmap = CreateCompatibleBitmap(source, width, height);
            if bitmap.is_invalid() {
                let _ = DeleteDC(memory);
                ReleaseDC(None, source);
                return None;
            }
            let previous = SelectObject(memory, bitmap.into());
            let copied = BitBlt(memory, 0, 0, width, height, Some(source), 0, 0, SRCCOPY).is_ok();
            let mut data = std::mem::take(&mut self.scratch);
            data.resize(usize::from(self.width) * usize::from(self.height) * 4, 0);
            let mut info = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: width,
                    biHeight: -height,
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB.0,
                    ..Default::default()
                },
                ..Default::default()
            };
            let rows = if copied {
                GetDIBits(
                    memory,
                    bitmap,
                    0,
                    height as u32,
                    Some(data.as_mut_ptr().cast()),
                    &mut info,
                    DIB_RGB_COLORS,
                )
            } else {
                0
            };
            SelectObject(memory, previous);
            let _ = DeleteObject(bitmap.into());
            let _ = DeleteDC(memory);
            ReleaseDC(None, source);
            if !copied || rows != height {
                self.scratch = data;
                return None;
            }
            let (changed, spare) = keep_if_changed(&mut self.last, data);
            self.scratch = spare;
            changed.then(|| RawFrame {
                width: self.width,
                height: self.height,
                data: self.last.clone(),
                format: PixelFormat::Bgra,
                timestamp_us: 0,
            })
        }
    }

    /// Attach this thread to whatever desktop currently has the input. Windows
    /// swaps the input desktop when a UAC prompt appears (to the secure
    /// desktop) and at the lock screen, so this must run before every frame:
    /// a thread left on the previous desktop captures a stale, frozen image.
    /// No window or hook is ever created on the capture thread, so it is
    /// free to move.
    fn select_input_desktop(&self) -> bool {
        crate::desktop::follow_here() != crate::desktop::Follow::Lost
    }
}

/// Stores `capture` as `last` when it differs. Returns whether it did and
/// the buffer left over for reuse.
fn keep_if_changed(last: &mut Vec<u8>, capture: Vec<u8>) -> (bool, Vec<u8>) {
    if *last == capture {
        return (false, capture);
    }
    (true, std::mem::replace(last, capture))
}

#[cfg(test)]
mod tests {
    use super::keep_if_changed;

    #[test]
    fn only_changed_captures_count_as_frames() {
        let mut last = Vec::new();
        let (changed, spare) = keep_if_changed(&mut last, vec![1, 2, 3]);
        assert!(changed && spare.is_empty());
        let (changed, spare) = keep_if_changed(&mut last, vec![1, 2, 3]);
        assert!(!changed);
        assert_eq!(spare, [1, 2, 3]);
        let (changed, spare) = keep_if_changed(&mut last, vec![1, 2, 4]);
        assert!(changed);
        assert_eq!((spare.as_slice(), last.as_slice()), (&[1, 2, 3][..], &[1, 2, 4][..]));
    }
}

impl ScreenCapturer for SecureDesktopCapturer {
    fn next_frame(&mut self) -> Option<RawFrame> {
        self.select_input_desktop()
            .then(|| self.capture())
            .flatten()
    }

    fn wait_frame(&mut self, timeout: Duration) -> Option<RawFrame> {
        std::thread::sleep(timeout.min(Duration::from_millis(33)));
        self.next_frame()
    }

    fn monitors(&self) -> Vec<MonitorInfo> {
        vec![self.monitor.clone()]
    }

    fn select_monitor(&mut self, id: u32) -> bool {
        id == self.monitor.id
    }
}
