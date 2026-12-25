use protocol::{
    clipboard::{
        valid_file_name, ClipboardContent, ClipboardFile, ClipboardMsg, MAX_CLIPBOARD,
        MAX_CLIPBOARD_FILES, MAX_CLIPBOARD_IMAGE, MAX_CLIPBOARD_MSG,
    },
    datamsg::DataMsg,
};
use std::{
    path::PathBuf,
    sync::{Arc, Mutex},
};

pub trait ClipboardBackend {
    fn read(&self) -> Option<ClipboardContent>;
    fn write(&self, content: &ClipboardContent);
    /// Files or folders copied in the OS file manager, if any.
    fn read_files(&self) -> Option<Vec<PathBuf>> {
        None
    }
    /// Put local files on the clipboard so the OS file manager can paste them.
    fn write_files(&self, _paths: &[PathBuf]) {}
}

/// Files or folders on this computer's clipboard right now, or an empty list.
/// Used when the user pastes them into the remote computer.
pub fn local_file_list() -> Vec<PathBuf> {
    arboard::Clipboard::new()
        .and_then(|mut clipboard| clipboard.get().file_list())
        .unwrap_or_default()
}

/// The local paths behind the file list this side last announced, so a
/// peer's paste can name an entry by index without ever seeing the path.
/// Cleared as soon as the clipboard holds something else.
#[derive(Debug, Clone, Default)]
pub struct SharedFiles(Arc<Mutex<Option<Announced>>>);

/// An announcement's sequence number and the paths behind its entries.
type Announced = (u64, Vec<PathBuf>);

impl SharedFiles {
    /// Entry `index` of announcement `seq`, if that is still what is shared.
    pub fn path(&self, seq: u64, index: u32) -> Option<PathBuf> {
        let shared = self.0.lock().unwrap_or_else(|error| error.into_inner());
        let (current, paths) = shared.as_ref()?;
        if *current != seq {
            return None;
        }
        paths.get(usize::try_from(index).ok()?).cloned()
    }
    /// Stop sharing, for example while clipboard sync is off.
    pub fn clear(&self) {
        self.set(None);
    }
    fn set(&self, value: Option<Announced>) {
        *self.0.lock().unwrap_or_else(|error| error.into_inner()) = value;
    }
}

/// Describe local paths for a file-list announcement: names and sizes only.
/// Entries that no longer exist or whose names cannot travel are left out,
/// and the kept paths line up with the returned entries. `None` when nothing
/// is left or the list is over the limit.
pub fn describe_files(paths: &[PathBuf]) -> Option<(Vec<ClipboardFile>, Vec<PathBuf>)> {
    if paths.len() > MAX_CLIPBOARD_FILES {
        return None;
    }
    let mut files = Vec::new();
    let mut kept = Vec::new();
    for path in paths {
        let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        let Ok(meta) = std::fs::metadata(path) else {
            continue;
        };
        if !valid_file_name(name) {
            continue;
        }
        files.push(ClipboardFile {
            name: name.to_owned(),
            size: if meta.is_dir() { 0 } else { meta.len() },
            is_dir: meta.is_dir(),
        });
        kept.push(path.clone());
    }
    (!files.is_empty()).then_some((files, kept))
}

/// Most text or PNG bytes we send, so the whole message fits a Data frame.
const MAX_SEND_TEXT: usize = MAX_CLIPBOARD_MSG - 12;
const MAX_SEND_PNG: usize = MAX_CLIPBOARD_MSG - 24;

pub struct ArboardBackend {
    clipboard: std::cell::RefCell<arboard::Clipboard>,
    /// Hash of the last raw image read and what it became, so an unchanged
    /// image is not PNG-encoded again on every poll.
    last_image: std::cell::RefCell<Option<(u64, Option<ClipboardContent>)>>,
}
impl ArboardBackend {
    pub fn new() -> Option<Self> {
        arboard::Clipboard::new().ok().map(|clipboard| Self {
            clipboard: std::cell::RefCell::new(clipboard),
            last_image: std::cell::RefCell::new(None),
        })
    }
}

fn raw_image_hash(width: u32, height: u32, rgba: &[u8]) -> u64 {
    use std::hash::Hasher;
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    hasher.write_u32(width);
    hasher.write_u32(height);
    hasher.write(rgba);
    hasher.finish()
}

/// A PNG clipboard image from raw RGBA, scaled down until it fits a Data
/// frame. `None` if it can't be encoded or still doesn't fit.
pub(crate) fn fitted_image(width: u32, height: u32, rgba: Vec<u8>) -> Option<ClipboardContent> {
    let mut image = image::RgbaImage::from_raw(width, height, rgba)?;
    for _ in 0..4 {
        let mut png = std::io::Cursor::new(Vec::new());
        image.write_to(&mut png, image::ImageFormat::Png).ok()?;
        let png = png.into_inner();
        if png.len() <= MAX_SEND_PNG {
            return Some(ClipboardContent::Image { width: image.width(), height: image.height(), png });
        }
        // PNG size roughly follows the pixel count.
        let scale = ((MAX_SEND_PNG as f64 / png.len() as f64).sqrt() * 0.9).min(0.9);
        let w = ((f64::from(image.width()) * scale) as u32).max(1);
        let h = ((f64::from(image.height()) * scale) as u32).max(1);
        image = image::imageops::resize(&image, w, h, image::imageops::FilterType::Triangle);
    }
    None
}
impl ClipboardBackend for ArboardBackend {
    fn read_files(&self) -> Option<Vec<PathBuf>> {
        let mut clipboard = self.clipboard.borrow_mut();
        clipboard
            .get()
            .file_list()
            .ok()
            .filter(|paths| !paths.is_empty())
    }
    fn write_files(&self, paths: &[PathBuf]) {
        let mut clipboard = self.clipboard.borrow_mut();
        let _ = clipboard.set().file_list(paths);
    }
    fn read(&self) -> Option<ClipboardContent> {
        let mut clipboard = self.clipboard.borrow_mut();
        // Text wins when both are there: it is what most apps paste and far
        // smaller than an image.
        if let Some(text) = clipboard.get_text().ok().filter(|text| !text.is_empty() && text.len() <= MAX_SEND_TEXT) {
            return Some(ClipboardContent::Text(text));
        }
        if let Ok(image) = clipboard.get_image() {
            if image.width == 0
                || image.height == 0
                || image.width > 16_384
                || image.height > 16_384
                || image.width.saturating_mul(image.height) > 100_000_000
            {
                return None;
            }
            let width = u32::try_from(image.width).ok()?;
            let height = u32::try_from(image.height).ok()?;
            let key = raw_image_hash(width, height, &image.bytes);
            if let Some((cached, content)) = &*self.last_image.borrow() {
                if *cached == key {
                    return content.clone();
                }
            }
            let content = fitted_image(width, height, image.bytes.into_owned());
            *self.last_image.borrow_mut() = Some((key, content.clone()));
            return content;
        }
        None
    }
    fn write(&self, content: &ClipboardContent) {
        let mut clipboard = self.clipboard.borrow_mut();
        match content {
            ClipboardContent::Text(text) if text.len() <= MAX_CLIPBOARD => {
                let _ = clipboard.set_text(text.clone());
            }
            ClipboardContent::Image { width, height, png }
                if png.len() <= MAX_CLIPBOARD_IMAGE && *width > 0 && *height > 0 =>
            {
                if let Ok(decoded) =
                    image::load_from_memory_with_format(png, image::ImageFormat::Png)
                {
                    if decoded.width() == *width && decoded.height() == *height {
                        let rgba = decoded.to_rgba8();
                        let _ = clipboard.set_image(arboard::ImageData {
                            width: *width as usize,
                            height: *height as usize,
                            bytes: rgba.into_raw().into(),
                        });
                    }
                }
            }
            _ => {}
        }
    }
}

/// Runs `work`, which touches the clipboard's files, with the rights file work
/// has. False if there are none and it did not run.
pub type FileAccess = fn(work: &mut dyn FnMut()) -> bool;

pub struct ClipboardSync<B: ClipboardBackend> {
    backend: B,
    last_seen: Option<ClipboardContent>,
    last_hash: Option<u64>,
    next_seq: u64,
    /// Set when copied files may be announced to the peer (the host side).
    files: Option<SharedFiles>,
    file_access: FileAccess,
}
impl<B: ClipboardBackend> ClipboardSync<B> {
    pub fn new(backend: B) -> Self {
        Self {
            backend,
            last_seen: None,
            last_hash: None,
            next_seq: 0,
            files: None,
            file_access: |work| {
                work();
                true
            },
        }
    }
    /// Use other rights than this process's own for copied files. While there
    /// are none, files are neither announced nor accepted.
    pub fn with_file_access(mut self, access: FileAccess) -> Self {
        self.file_access = access;
        self
    }
    fn describe(&self, paths: &[PathBuf]) -> Option<(Vec<ClipboardFile>, Vec<PathBuf>)> {
        let mut described = None;
        (self.file_access)(&mut || described = describe_files(paths));
        described
    }
    /// Announce copied files to the peer and record their paths in `shared`.
    /// Without it copied files are never announced, and their file names are
    /// not sent as text either.
    pub fn with_file_sharing(mut self, shared: SharedFiles) -> Self {
        self.files = Some(shared);
        self
    }
    /// Put files received from the peer on the local clipboard without
    /// announcing them back.
    pub fn apply_files(&mut self, paths: &[PathBuf]) {
        if !(self.file_access)(&mut || self.backend.write_files(paths)) {
            return;
        }
        if let Some((files, _)) = self.describe(paths) {
            let content = ClipboardContent::Files(files);
            self.last_hash = Some(hash(&content));
            self.last_seen = Some(content);
        }
        if let Some(shared) = &self.files {
            shared.clear();
        }
    }
    pub fn backend(&self) -> &B {
        &self.backend
    }
    pub fn backend_mut(&mut self) -> &mut B {
        &mut self.backend
    }
    pub fn apply(&mut self, content: &ClipboardContent) {
        self.backend.write(content);
        self.last_hash = Some(hash(content));
        // The OS may hand back something else (macOS re-encodes images,
        // Windows changes line endings). Record that so it isn't sent back.
        if let Some(back) = self.backend.read() {
            self.last_seen = Some(back);
        }
    }
    pub fn poll(&mut self) -> Option<ClipboardMsg> {
        let local_files = self
            .backend
            .read_files()
            .map(|paths| self.describe(&paths));
        let (content, paths) = match local_files {
            Some(Some((files, paths))) => (ClipboardContent::Files(files), Some(paths)),
            // Files that can't be shared, whose names aren't sent as text
            // either. What was shared before is no longer on the clipboard.
            Some(None) => {
                if let Some(shared) = &self.files {
                    shared.clear();
                }
                self.last_seen = Some(ClipboardContent::Files(Vec::new()));
                return None;
            }
            None => (self.backend.read()?, None),
        };
        if self.last_seen.is_none() {
            self.last_seen = Some(content);
            return None;
        }
        if self.last_seen.as_ref() == Some(&content) {
            return None;
        }
        self.last_seen = Some(content.clone());
        if let Some(shared) = &self.files {
            shared.clear();
        }
        if self.last_hash == Some(hash(&content)) {
            return None;
        }
        let paths = match (paths, &self.files) {
            (Some(paths), Some(_)) => Some(paths),
            (Some(_), None) => return None,
            (None, _) => None,
        };
        // Receivers drop Data frames over 256 KiB without a word, so never
        // send what wouldn't fit.
        let message = ClipboardMsg { seq: self.next_seq, content };
        if !message.fits_data_frame() {
            return None;
        }
        self.next_seq = self.next_seq.wrapping_add(1);
        if let (Some(paths), Some(shared)) = (paths, &self.files) {
            shared.set(Some((message.seq, paths)));
        }
        Some(message)
    }
    pub fn poll_data(&mut self) -> Option<DataMsg> {
        self.poll().map(DataMsg::Clipboard)
    }
}
fn hash(content: &ClipboardContent) -> u64 {
    let bytes: Vec<u8> = match content {
        ClipboardContent::Text(t) => t.as_bytes().to_vec(),
        ClipboardContent::Image { width, height, png } => [
            width.to_be_bytes().as_slice(),
            height.to_be_bytes().as_slice(),
            png,
        ]
        .concat(),
        ClipboardContent::Files(files) => files
            .iter()
            .flat_map(|file| {
                [
                    &[u8::from(file.is_dir)],
                    file.size.to_be_bytes().as_slice(),
                    file.name.as_bytes(),
                    &[0],
                ]
                .concat()
            })
            .collect(),
    };
    bytes.iter().fold(0xcbf29ce484222325, |h, b| {
        (h ^ u64::from(*b)).wrapping_mul(0x100000001b3)
    })
}
#[derive(Debug, Default)]
pub struct FakeBackend {
    content: std::cell::RefCell<Option<ClipboardContent>>,
    files: std::cell::RefCell<Option<Vec<PathBuf>>>,
}
impl FakeBackend {
    pub fn new() -> Self {
        Self::default()
    }
    pub fn set_text(&mut self, text: impl Into<String>) {
        *self.content.get_mut() = Some(ClipboardContent::Text(text.into()));
        *self.files.get_mut() = None;
    }
    pub fn set_files(&mut self, paths: Vec<PathBuf>) {
        *self.files.get_mut() = Some(paths);
    }
    pub fn files(&self) -> Option<Vec<PathBuf>> {
        self.files.borrow().clone()
    }
}
impl ClipboardBackend for FakeBackend {
    fn read(&self) -> Option<ClipboardContent> {
        self.content.borrow().clone()
    }
    fn write(&self, content: &ClipboardContent) {
        *self.content.borrow_mut() = Some(content.clone());
        *self.files.borrow_mut() = None;
    }
    fn read_files(&self) -> Option<Vec<PathBuf>> {
        self.files.borrow().clone()
    }
    fn write_files(&self, paths: &[PathBuf]) {
        *self.files.borrow_mut() = Some(paths.to_vec());
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn local_text_change_detected() {
        let mut b = FakeBackend::new();
        b.set_text("hello");
        let mut s = ClipboardSync::new(b);
        assert_eq!(s.poll(), None);
        s.backend_mut().set_text("world");
        assert_eq!(s.poll(), Some(ClipboardMsg::text(0, "world".into())));
    }
    #[test]
    fn local_image_change_detected_and_echo_suppressed() {
        let mut b = FakeBackend::new();
        b.content.get_mut().replace(ClipboardContent::Image {
            width: 1,
            height: 1,
            png: vec![1],
        });
        let mut s = ClipboardSync::new(b);
        assert_eq!(s.poll(), None);
        let image = ClipboardContent::Image {
            width: 2,
            height: 3,
            png: vec![4, 5],
        };
        s.backend().write(&image);
        assert_eq!(
            s.poll(),
            Some(ClipboardMsg {
                seq: 0,
                content: image.clone()
            })
        );
        s.apply(&image);
        assert_eq!(s.poll(), None);
    }
    fn temp_files() -> (PathBuf, PathBuf, PathBuf) {
        let root = std::env::temp_dir().join(format!(
            "opendesk-clip-{}-{}",
            std::process::id(),
            crate::filexfer::next_transfer_id()
        ));
        let file = root.join("notes.txt");
        let dir = root.join("photos");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(&file, b"hello").unwrap();
        (root, file, dir)
    }
    #[test]
    fn copied_files_are_announced_by_name_and_resolved_by_index() {
        let (root, file, dir) = temp_files();
        let mut b = FakeBackend::new();
        b.set_text("before");
        let shared = SharedFiles::default();
        let mut s = ClipboardSync::new(b).with_file_sharing(shared.clone());
        assert_eq!(s.poll(), None);
        s.backend_mut()
            .set_files(vec![file.clone(), root.join("gone.bin"), dir.clone()]);
        let msg = s.poll().unwrap();
        assert_eq!(
            msg.content,
            ClipboardContent::Files(vec![
                ClipboardFile {
                    name: "notes.txt".into(),
                    size: 5,
                    is_dir: false
                },
                ClipboardFile {
                    name: "photos".into(),
                    size: 0,
                    is_dir: true
                },
            ])
        );
        // Only names travel; the paths stay here, looked up by index.
        let wire = String::from_utf8_lossy(&msg.to_bytes()).into_owned();
        assert!(!wire.contains(&root.display().to_string()));
        assert_eq!(shared.path(msg.seq, 0), Some(file));
        assert_eq!(shared.path(msg.seq, 1), Some(dir));
        assert_eq!(shared.path(msg.seq, 2), None);
        assert_eq!(shared.path(msg.seq + 1, 0), None);
        // Copying something else stops sharing the old list.
        s.backend_mut().set_text("after");
        assert!(s.poll().is_some());
        assert_eq!(shared.path(msg.seq, 0), None);
        std::fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn copied_files_stay_private_without_file_sharing() {
        let (root, file, _) = temp_files();
        let mut b = FakeBackend::new();
        b.set_text("before");
        let mut s = ClipboardSync::new(b);
        assert_eq!(s.poll(), None);
        s.backend_mut().set_files(vec![file]);
        // Neither the list nor the file names as text are sent.
        assert_eq!(s.poll(), None);
        assert_eq!(s.poll(), None);
        std::fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn pasted_files_land_on_the_clipboard_without_echo() {
        let (root, file, dir) = temp_files();
        let mut b = FakeBackend::new();
        b.set_text("before");
        let shared = SharedFiles::default();
        let mut s = ClipboardSync::new(b).with_file_sharing(shared.clone());
        assert_eq!(s.poll(), None);
        let paths = vec![file, dir];
        s.apply_files(&paths);
        assert_eq!(s.backend().files(), Some(paths));
        assert_eq!(s.poll(), None);
        assert_eq!(shared.path(0, 0), None);
        std::fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn files_are_left_alone_without_the_rights_to_them() {
        let (root, file, _) = temp_files();
        let mut b = FakeBackend::new();
        b.set_text("before");
        let shared = SharedFiles::default();
        let mut s = ClipboardSync::new(b).with_file_sharing(shared.clone()).with_file_access(|_| false);
        assert_eq!(s.poll(), None);
        s.apply_files(std::slice::from_ref(&file));
        assert_eq!(s.backend().files(), None);
        s.backend_mut().set_files(vec![file.clone()]);
        assert_eq!(s.poll(), None);
        // Announced once somebody is signed in.
        s.file_access = |work| {
            work();
            true
        };
        let msg = s.poll().unwrap();
        assert_eq!(shared.path(msg.seq, 0), Some(file));
        // The list is gone as soon as other files replace it.
        s.backend_mut().set_files(vec![root.join("gone.bin")]);
        assert_eq!(s.poll(), None);
        assert_eq!(shared.path(msg.seq, 0), None);
        std::fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn text_too_big_for_a_data_frame_is_not_sent() {
        let mut b = FakeBackend::new();
        b.set_text("before");
        let mut s = ClipboardSync::new(b);
        assert_eq!(s.poll(), None);
        s.backend_mut().set_text("x".repeat(MAX_CLIPBOARD_MSG));
        assert_eq!(s.poll(), None);
        s.backend_mut().set_text("x".repeat(MAX_SEND_TEXT));
        assert!(s.poll().is_some());
    }
    /// Hands back a different PNG than it was given, like macOS does.
    struct Reencoding(FakeBackend);
    impl ClipboardBackend for Reencoding {
        fn read(&self) -> Option<ClipboardContent> {
            self.0.read()
        }
        fn write(&self, content: &ClipboardContent) {
            let mut content = content.clone();
            if let ClipboardContent::Image { png, .. } = &mut content {
                png.push(0);
            }
            self.0.write(&content);
        }
    }
    #[test]
    fn reencoded_image_is_not_echoed() {
        let mut b = FakeBackend::new();
        b.set_text("before");
        let mut s = ClipboardSync::new(Reencoding(b));
        assert_eq!(s.poll(), None);
        s.apply(&ClipboardContent::Image { width: 1, height: 1, png: vec![1, 2] });
        assert_eq!(s.poll(), None);
    }
    #[test]
    fn big_images_are_scaled_to_fit() {
        // Noise barely compresses, so the full-size PNG is far over the cap.
        let (width, height) = (700u32, 700u32);
        let mut seed = 1u32;
        let rgba: Vec<u8> = (0..width * height * 4)
            .map(|_| {
                seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12_345);
                (seed >> 16) as u8
            })
            .collect();
        let Some(ClipboardContent::Image { width: w, height: h, png }) = fitted_image(width, height, rgba) else {
            panic!("no image");
        };
        assert!(png.len() <= MAX_SEND_PNG);
        assert!(w < width && h < height);
        let decoded = image::load_from_memory_with_format(&png, image::ImageFormat::Png).unwrap();
        assert_eq!((decoded.width(), decoded.height()), (w, h));
        let small = fitted_image(2, 2, vec![255; 16]);
        assert!(matches!(small, Some(ClipboardContent::Image { width: 2, height: 2, .. })));
    }
    #[test]
    fn oversized_file_lists_are_not_described() {
        let paths = vec![PathBuf::from("/x"); MAX_CLIPBOARD_FILES + 1];
        assert!(describe_files(&paths).is_none());
    }
}
