//! The host's mouse cursor shape, read so the viewer can draw a matching
//! pointer locally instead of waiting for it in the video.
//!
//! Capture runs with the hardware cursor excluded from the frame, so the
//! viewer's own pointer stands in for it. [`sample`] reports the host's current
//! cursor image (or that it is hidden), and [`CursorFeed`] turns changes into
//! `CursorImage` / `CursorRef` / `CursorHidden` for viewers that asked.

/// A cursor image in straight-alpha RGBA, top row first.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CursorImage {
    pub width: u16,
    pub height: u16,
    /// The click point within the image.
    pub hot_x: u16,
    pub hot_y: u16,
    pub rgba: Vec<u8>,
}

/// What the pointer looks like right now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CursorSample {
    /// The platform could not report the cursor; leave the viewer's pointer be.
    Unavailable,
    /// The cursor is hidden (for example a game captured the mouse).
    Hidden,
    /// The cursor is visible with this image.
    Visible(CursorImage),
}

/// A cheap fingerprint so the session only resends the shape when it changes.
pub fn fingerprint(image: &CursorImage) -> u64 {
    // FNV-1a over the dimensions, hotspot and pixels.
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    let mut mix = |byte: u8| {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    };
    for value in [image.width, image.height, image.hot_x, image.hot_y] {
        mix(value as u8);
        mix((value >> 8) as u8);
    }
    for &byte in &image.rgba {
        mix(byte);
    }
    hash
}

/// The host's current cursor. Cheap enough to poll a few times a second.
pub fn sample() -> CursorSample {
    platform::sample()
}

#[cfg(target_os = "macos")]
#[path = "cursor/macos.rs"]
mod platform;

#[cfg(target_os = "windows")]
#[path = "cursor/windows.rs"]
mod platform;

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
mod platform {
    /// No cursor-shape source on this platform yet; the viewer keeps its own
    /// default pointer.
    pub(super) fn sample() -> super::CursorSample {
        super::CursorSample::Unavailable
    }
}

/// At most one cursor change per this long (about 5 a second), so animated
/// cursors stay well inside the relay's control-message budget.
pub const MIN_CHANGE_GAP: std::time::Duration = std::time::Duration::from_millis(200);
/// Shapes remembered per session; later new shapes are always sent whole.
/// The viewer keeps the same first ones, so every `CursorRef` resolves.
pub const MAX_CACHED: usize = 128;
/// Larger PNGs are not sent: they would not fit in a control message.
const MAX_PNG_BASE64: usize = 48 * 1024;

/// Turns cursor samples into the messages one viewer needs: the PNG the
/// first time a shape is seen, a short `CursorRef` after that, and nothing
/// when the shape did not change.
pub struct CursorFeed {
    /// The last fingerprint handled; `u64::MAX` stands for hidden.
    last: Option<u64>,
    sent_at: Option<std::time::Instant>,
    ids: std::collections::HashMap<u64, u32>,
    next_id: u32,
}

impl Default for CursorFeed {
    fn default() -> Self {
        Self::new()
    }
}

impl CursorFeed {
    pub fn new() -> Self {
        Self { last: None, sent_at: None, ids: std::collections::HashMap::new(), next_id: 1 }
    }

    /// What to send for `sample`, if anything. A change inside
    /// [`MIN_CHANGE_GAP`] is held back and picked up by a later sample.
    pub fn next(&mut self, sample: CursorSample, now: std::time::Instant) -> Option<protocol::control::Control> {
        use protocol::control::Control;
        let fingerprint = match &sample {
            CursorSample::Unavailable => return None,
            CursorSample::Hidden => u64::MAX,
            CursorSample::Visible(image) => fingerprint(image),
        };
        if self.last == Some(fingerprint) {
            return None;
        }
        if self.sent_at.is_some_and(|at| now.duration_since(at) < MIN_CHANGE_GAP) {
            return None;
        }
        self.last = Some(fingerprint);
        let message = match sample {
            CursorSample::Unavailable => return None,
            CursorSample::Hidden => Control::CursorHidden,
            CursorSample::Visible(image) => match self.ids.get(&fingerprint) {
                Some(&id) => Control::CursorRef { id },
                None => {
                    let png = encode_png(&image)?;
                    let id = self.next_id;
                    self.next_id = self.next_id.wrapping_add(1);
                    if self.ids.len() < MAX_CACHED {
                        self.ids.insert(fingerprint, id);
                    }
                    Control::CursorImage { id, width: image.width, height: image.height, hot_x: image.hot_x, hot_y: image.hot_y, png }
                }
            },
        };
        self.sent_at = Some(now);
        Some(message)
    }
}

/// The image as base64 PNG, or `None` if it is malformed or too large.
fn encode_png(image: &CursorImage) -> Option<String> {
    use base64::Engine;
    use image::ImageEncoder;
    let (width, height) = (u32::from(image.width), u32::from(image.height));
    if width == 0 || height == 0 || image.rgba.len() != width as usize * height as usize * 4 {
        return None;
    }
    let mut png = Vec::new();
    image::codecs::png::PngEncoder::new(&mut png).write_image(&image.rgba, width, height, image::ExtendedColorType::Rgba8).ok()?;
    let encoded = base64::engine::general_purpose::STANDARD.encode(png);
    (encoded.len() <= MAX_PNG_BASE64).then_some(encoded)
}

#[cfg(test)]
mod tests {
    use super::*;
    use protocol::control::Control;
    use std::time::{Duration, Instant};

    fn shape(color: u8) -> CursorSample {
        CursorSample::Visible(CursorImage { width: 32, height: 32, hot_x: 1, hot_y: 2, rgba: vec![color; 32 * 32 * 4] })
    }

    #[test]
    fn sends_png_once_then_refs() {
        let mut feed = CursorFeed::new();
        let start = Instant::now();
        let Some(Control::CursorImage { id: first, width: 32, height: 32, hot_x: 1, hot_y: 2, png }) = feed.next(shape(1), start) else { panic!("expected an image") };
        // Far smaller than the 4 KiB of raw pixels, let alone a number array.
        assert!(png.len() < 1024, "{} bytes", png.len());
        assert!(base64::Engine::decode(&base64::engine::general_purpose::STANDARD, &png).unwrap().starts_with(b"\x89PNG"));
        assert_eq!(feed.next(shape(1), start + Duration::from_secs(1)), None, "unchanged");
        let Some(Control::CursorImage { id: second, .. }) = feed.next(shape(2), start + Duration::from_secs(2)) else { panic!() };
        assert_ne!(first, second);
        assert_eq!(feed.next(shape(1), start + Duration::from_secs(3)), Some(Control::CursorRef { id: first }));
        assert_eq!(feed.next(CursorSample::Hidden, start + Duration::from_secs(4)), Some(Control::CursorHidden));
        assert_eq!(feed.next(CursorSample::Unavailable, start + Duration::from_secs(5)), None);
        assert_eq!(feed.next(shape(2), start + Duration::from_secs(6)), Some(Control::CursorRef { id: second }));
    }

    #[test]
    fn animated_cursors_are_throttled() {
        let mut feed = CursorFeed::new();
        let start = Instant::now();
        let mut sent = 0;
        // A cursor animating every 66 ms for two seconds.
        for frame in 0..30u32 {
            let at = start + Duration::from_millis(u64::from(frame) * 66);
            if feed.next(shape((frame % 8) as u8), at).is_some() {
                sent += 1;
            }
        }
        assert!(sent <= 11, "{sent} changes in 2 s");
        // A change held back is sent once the gap has passed.
        let mut feed = CursorFeed::new();
        assert!(feed.next(shape(1), start).is_some());
        assert_eq!(feed.next(shape(2), start + Duration::from_millis(50)), None);
        assert!(matches!(feed.next(shape(2), start + Duration::from_millis(250)), Some(Control::CursorImage { .. })));
    }

    #[test]
    fn malformed_images_are_skipped() {
        let mut feed = CursorFeed::new();
        let bad = CursorSample::Visible(CursorImage { width: 4, height: 4, hot_x: 0, hot_y: 0, rgba: vec![0; 3] });
        assert_eq!(feed.next(bad, Instant::now()), None);
    }
}
