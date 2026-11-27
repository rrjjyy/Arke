//! Thumbnail and system icon cache, one per app, shared by all tabs and windows.
//!
//! - Thumbnails: 3 background threads read via `Fs::read` and decode with `arke_core::thumbs`.
//!   Each result is also kept compressed ([`arke_core::thumb_cache`]) in memory and on disk, so
//!   seeing it again costs a 0.1–0.2 ms decode instead of reading the original.
//! - System icons: 1 background thread (COM STA), only for `.exe`, `.lnk`, `.ico`.
//! - Both only on local fixed drives (cached per drive letter; the check itself runs in the
//!   background).
//! - The visible tab calls [`MediaStore::want`] every frame with visible items first; requests
//!   scrolled away are dropped before work starts (`arke_core::loader`).
//! - Decoded images have a small budget: least recently used ones are freed and removed from the GPU
//!   atlas, but never the ones on screen or one page around it. Scrolling back decodes them again
//!   from the compressed copy, on the UI thread while it fits in a few milliseconds.

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, LazyLock, OnceLock};
use std::time::{Duration, Instant, SystemTime};

use arke_core::entry::EntryKind;
use arke_core::filetype::{
    MAX_THUMBNAIL_SOURCE, can_design_thumbnail, can_pdf_thumbnail, can_thumbnail,
    can_video_thumbnail, wants_system_icon, wants_type_icon,
};
use arke_core::loader::Loader;
use arke_core::thumb_cache::{ThumbCache, ThumbKey};
use arke_core::thumbs::{
    SOURCE_SIZES, THUMBNAIL_SIZE, Thumbnail, decode_design_thumbnail, decode_thumbnail,
};
use arke_core::{Entry, Fs};
use gpui::{App, AppContext, Context, Entity, Global, RenderImage, Task};
use parking_lot::Mutex;

use crate::explorer::Services;

/// System icon pixel size (the grid shows them at 64 px, the list at 16).
pub(crate) const SYSTEM_ICON_SIZE: u32 = 64;
/// Path of a type icon's key: `*` can't be in a file name, so it never names a file.
const TYPE_ICON_PREFIX: &str = "*.";
/// Decoded pixel bytes kept beyond what is on screen and a page around it. A 192px thumbnail is
/// about 150 KB, so roughly 100 fit; the compressed copies cover the rest.
const CACHE_BUDGET: usize = 16 * 1024 * 1024;
/// Compressed thumbnails in memory: 5–15 KB each, so several thousand.
const COMPRESSED_BUDGET: usize = 48 * 1024 * 1024;
/// The disk cache folder's cap (`%LOCALAPPDATA%\Arke\thumbs`): tens of thousands of thumbnails.
const DISK_CAP: u64 = 256 * 1024 * 1024;
/// Time per frame for decoding compressed thumbnails on the UI thread (the rest go to the loader).
const SYNC_DECODE: Duration = Duration::from_millis(3);
/// The normal listing watches its own children only. Recheck visible covers for edits inside
/// a child folder, even if the folder's own last-write time did not change.
const FOLDER_RECHECK: Duration = Duration::from_secs(12);
const FOLDER_CACHE_MAX: usize = 384;

/// Thumbnails the background loader was asked for (tests).
#[cfg(test)]
pub(crate) static THUMBNAIL_LOADS: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

/// Compressed thumbnails in memory and on disk, for every window. Tests keep them in memory only.
pub(crate) fn thumb_cache() -> &'static ThumbCache {
    static CACHE: OnceLock<ThumbCache> = OnceLock::new();
    CACHE.get_or_init(|| {
        let dir = std::env::var_os("LOCALAPPDATA")
            .filter(|_| !cfg!(test))
            .map(|d| PathBuf::from(d).join("Arke").join("thumbs"));
        ThumbCache::new(COMPRESSED_BUDGET, dir.map(|d| (d, DISK_CAP)))
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum MediaKind {
    Thumbnail,
    Design,
    FolderPreview,
    SystemIcon,
    /// A video's thumbnail: a frame, from Windows, made in a separate process (`thumb_host.rs`).
    Video,
    /// A PDF's first page, rendered by Windows in process (the same renderer as the preview).
    Pdf,
}

impl MediaKind {
    /// A picture of the content (shown like a photo), not an icon.
    pub(crate) const fn is_picture(self) -> bool {
        matches!(
            self,
            Self::Thumbnail | Self::Design | Self::FolderPreview | Self::Video | Self::Pdf
        )
    }
}

/// File path plus mtime and size: an edited file gets a new key and never a stale thumbnail.
/// Thumbnails also carry the size they are decoded at (one of [`SOURCE_SIZES`]).
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct MediaKey {
    pub(crate) path: PathBuf,
    modified: Option<SystemTime>,
    size: u64,
    pub(crate) kind: MediaKind,
    /// Longest side to decode a thumbnail at; 0 for system icons.
    px: u32,
    cover: Option<Arc<str>>,
}

/// Per extension: whether the registered icon is the file itself (so no type icon exists), as
/// far as the background lookup ([`start_icon_probe`]) has found out; `false` until it answers.
#[derive(Default)]
struct PerFileIcons {
    known: HashMap<String, bool>,
    asked: HashSet<String>,
}

static PER_FILE_ICONS: LazyLock<Mutex<PerFileIcons>> = LazyLock::new(Mutex::default);
static PROBE: OnceLock<flume::Sender<String>> = OnceLock::new();

fn icon_is_per_file(ext: &str) -> bool {
    let mut state = PER_FILE_ICONS.lock();
    if let Some(&known) = state.known.get(ext) {
        return known;
    }
    if let Some(probe) = PROBE.get()
        && state.asked.insert(ext.to_owned())
    {
        let _ = probe.send(ext.to_owned());
    }
    drop(state);
    false
}

/// Starts the thread that reads the `DefaultIcon` registered for each extension asked about
/// (`source`; the registry is never read on the UI thread). `changed` runs after answers
/// arrived, so views ask for the right icons.
pub(crate) fn start_icon_probe(
    source: impl Fn(&str) -> Option<String> + Send + 'static,
    changed: impl Fn() + Send + 'static,
) {
    let (tx, rx) = flume::unbounded::<String>();
    if PROBE.set(tx).is_err() {
        return;
    }
    let spawned = std::thread::Builder::new()
        .name("icon-probe".into())
        .spawn(move || {
            while let Ok(ext) = rx.recv() {
                let per_file = source(&ext)
                    .is_some_and(|icon| arke_core::filetype::default_icon_is_the_file(&icon));
                PER_FILE_ICONS.lock().known.insert(ext, per_file);
                changed();
            }
        });
    if let Err(e) = spawned {
        log::warn!("icon probe thread: {e}");
    }
}

impl MediaKey {
    /// Whether (and which) media this item needs, with thumbnails at the default size. With
    /// `thumbnails` false (Details view) only system icons.
    pub(crate) fn for_entry(dir: &Path, entry: &Entry, thumbnails: bool) -> Option<Self> {
        Self::sized(dir, entry, thumbnails.then_some(THUMBNAIL_SIZE))
    }

    /// Like [`Self::for_entry`], with thumbnails decoded at `thumbnail_px` (`None`: no
    /// thumbnails). `entry.name` may be a nested tree row's relative path.
    pub(crate) fn sized(dir: &Path, entry: &Entry, thumbnail_px: Option<u32>) -> Option<Self> {
        Self::at(dir.join(&*entry.name), entry, thumbnail_px)
    }

    /// Key for the file at `path` (whose listing entry is `entry`).
    pub(crate) fn at(path: PathBuf, entry: &Entry, thumbnail_px: Option<u32>) -> Option<Self> {
        if let Some(px) = thumbnail_px.filter(|_| can_design_thumbnail(entry)) {
            return Some(Self {
                path,
                modified: entry.modified,
                size: entry.size,
                kind: MediaKind::Design,
                px,
                cover: None,
            });
        }
        if wants_type_icon(entry)
            && !entry.is_cloud_placeholder()
            && icon_is_per_file(entry.extension())
        {
            // The registered icon is the file's own (`%1`): ask for this file, like `.ico`. Not
            // for an online-only cloud file: reading it would download it.
            return Some(Self {
                path,
                modified: entry.modified,
                size: entry.size,
                kind: MediaKind::SystemIcon,
                px: 0,
                cover: None,
            });
        }
        if let Some(key) = Self::type_icon(entry) {
            return Some(key);
        }
        let (kind, px) = if wants_system_icon(entry) {
            (MediaKind::SystemIcon, 0)
        } else if can_video_thumbnail(entry) {
            (MediaKind::Video, thumbnail_px?)
        } else if can_pdf_thumbnail(entry) {
            (MediaKind::Pdf, thumbnail_px?)
        } else {
            (
                MediaKind::Thumbnail,
                thumbnail_px.filter(|_| can_thumbnail(entry))?,
            )
        };
        Some(Self {
            path,
            modified: entry.modified,
            size: entry.size,
            kind,
            px,
            cover: None,
        })
    }

    /// A directory cover depends on both the directory entry and the saved choice.
    pub(crate) fn folder(path: PathBuf, entry: &Entry, px: u32, cover: Option<Arc<str>>) -> Self {
        Self {
            path,
            modified: entry.modified,
            size: 0,
            kind: MediaKind::FolderPreview,
            px,
            cover,
        }
    }

    pub(crate) fn cover_file(path: PathBuf, entry: &Entry, px: u32) -> Self {
        Self {
            path,
            modified: entry.modified,
            size: entry.size,
            kind: MediaKind::Thumbnail,
            px,
            cover: None,
        }
    }

    /// Key for the icon Windows has for `entry`'s type ([`wants_type_icon`]): one per
    /// extension, shared by every file of that type. Reads no file, so also for folders where
    /// thumbnails and file icons aren't loaded (network shares).
    pub(crate) fn type_icon(entry: &Entry) -> Option<Self> {
        (wants_type_icon(entry)
            && (entry.is_cloud_placeholder() || !icon_is_per_file(entry.extension())))
        .then(|| Self {
            path: PathBuf::from(format!("{TYPE_ICON_PREFIX}{}", entry.extension())),
            modified: None,
            size: 0,
            kind: MediaKind::SystemIcon,
            px: 0,
            cover: None,
        })
    }

    /// The extension of a [`Self::type_icon`] key.
    fn type_icon_extension(&self) -> Option<&str> {
        self.path.to_str()?.strip_prefix(TYPE_ICON_PREFIX)
    }

    fn thumb_key(&self) -> ThumbKey {
        ThumbKey {
            path: self.path.clone(),
            modified: self.modified,
            size: self.size,
            px: self.px,
        }
    }
}

enum MediaEvent {
    FolderLoaded(MediaKey, Option<(MediaKey, Thumbnail)>),
    Loaded(MediaKey, Option<Thumbnail>),
    /// The thumbnail host couldn't be asked: nothing is kept, so the item is asked again the next
    /// time it's wanted (by then the host may start).
    Unavailable(MediaKey),
    LocalDisk(PathBuf, bool),
}

struct GlobalMedia(Entity<MediaStore>);

impl Global for GlobalMedia {}

pub(crate) struct MediaStore {
    services: Services,
    /// `None` means loading failed (not retried until the file changes)
    cache: HashMap<MediaKey, Option<Arc<RenderImage>>>,
    /// Recency order (oldest first)
    order: VecDeque<MediaKey>,
    bytes: usize,
    thumbs: Loader<MediaKey>,
    designs: Loader<MediaKey>,
    folders: Loader<MediaKey>,
    folder_checks: HashMap<MediaKey, (Instant, Option<MediaKey>)>,
    folder_timer: Option<Task<()>>,
    picker_wanted: Vec<MediaKey>,
    icons: Loader<MediaKey>,
    videos: Loader<MediaKey>,
    pdfs: Loader<MediaKey>,
    last_wanted: Vec<MediaKey>,
    /// Wanted by the main list (in priority order)
    main_wanted: Vec<MediaKey>,
    /// Wanted by the side column (column view's parent), queued after the main list
    side_wanted: Vec<MediaKey>,
    local_disk: HashMap<PathBuf, bool>,
    local_pending: HashSet<PathBuf>,
    tx: flume::Sender<MediaEvent>,
    _task: Task<()>,
}

/// Drive root (`C:\`); `None` for UNC or relative paths (never thumbnailed).
fn drive_root(path: &Path) -> Option<PathBuf> {
    match path.components().next()? {
        Component::Prefix(p) if matches!(p.kind(), std::path::Prefix::Disk(_)) => Some(
            PathBuf::from(format!("{}\\", p.as_os_str().to_string_lossy())),
        ),
        _ => None,
    }
}

pub(crate) fn to_render_image(t: Thumbnail) -> Option<Arc<RenderImage>> {
    let mut bgra = t.rgba;
    for p in bgra.as_chunks_mut::<4>().0 {
        p.swap(0, 2);
    }
    let buffer = image::RgbaImage::from_raw(t.width, t.height, bgra)?;
    Some(Arc::new(RenderImage::new(vec![image::Frame::new(buffer)])))
}

/// Converts a loaded image back to pixels (BGRA to RGBA).
pub(crate) fn thumbnail_of(image: &RenderImage) -> Option<Thumbnail> {
    let size = image.size(0);
    let mut rgba = image.as_bytes(0)?.to_vec();
    for p in rgba.as_chunks_mut::<4>().0 {
        p.swap(0, 2);
    }
    Some(Thumbnail {
        width: u32::try_from(size.width.0).ok()?,
        height: u32::try_from(size.height.0).ok()?,
        rgba,
    })
}

/// Pixels with less alpha than this are ignored when judging an icon (rounding noise).
const FAINT_ALPHA: u8 = 16;
/// Brightest channel a "dark" glyph pixel may have.
const DARK_MAX: u8 = 96;
/// Widest spread between a pixel's channels for it to count as gray.
const GRAY_SPREAD: u8 = 24;

/// Whether BGRA `pixels` are a monochrome dark glyph: every visible pixel is a dark, near-gray
/// color. Windows hands out these for the light theme, and they vanish on a dark menu.
pub(crate) fn is_dark_mono(pixels: &[u8]) -> bool {
    let mut seen = false;
    for p in pixels.as_chunks::<4>().0 {
        if p[3] < FAINT_ALPHA {
            continue;
        }
        let hi = p[0].max(p[1]).max(p[2]);
        let lo = p[0].min(p[1]).min(p[2]);
        if hi > DARK_MAX || hi - lo > GRAY_SPREAD {
            return false;
        }
        seen = true;
    }
    seen
}

/// A Windows menu icon, with a copy drawn in the dark theme's text color when the icon is a dark
/// monochrome glyph. Made once, where the icon is decoded, not per frame.
#[derive(Clone)]
pub(crate) struct MenuIcon {
    image: Arc<RenderImage>,
    light_on_dark: Option<Arc<RenderImage>>,
}

impl MenuIcon {
    pub(crate) fn new(image: Arc<RenderImage>) -> Self {
        let light_on_dark = recolored(&image);
        Self {
            image,
            light_on_dark,
        }
    }

    /// The image to draw in the current theme.
    pub(crate) fn shown(&self) -> Arc<RenderImage> {
        match &self.light_on_dark {
            Some(twin) if crate::theme::is_dark() => Arc::clone(twin),
            _ => Arc::clone(&self.image),
        }
    }

    /// The icon as Windows gave it.
    pub(crate) const fn original(&self) -> &Arc<RenderImage> {
        &self.image
    }
}

/// `image` redrawn in the dark theme's text color, keeping each pixel's alpha, if it is a dark
/// monochrome glyph.
fn recolored(image: &RenderImage) -> Option<Arc<RenderImage>> {
    let size = image.size(0);
    let (w, h) = (
        u32::try_from(size.width.0).ok()?,
        u32::try_from(size.height.0).ok()?,
    );
    let bytes = image.as_bytes(0).filter(|b| is_dark_mono(b))?;
    let ink = crate::theme::dark_text();
    let [b, g, r] = [ink.b, ink.g, ink.r].map(|c| (c.clamp(0., 1.) * 255.).round() as u8);
    let mut pixels = bytes.to_vec();
    for p in pixels.as_chunks_mut::<4>().0 {
        p[..3].copy_from_slice(&[b, g, r]);
    }
    let buffer = image::RgbaImage::from_raw(w, h, pixels)?;
    Some(Arc::new(RenderImage::new(vec![image::Frame::new(buffer)])))
}

impl MediaStore {
    /// Get the global media cache, creating it on first use.
    pub(crate) fn global(services: &Services, cx: &mut App) -> Entity<Self> {
        if let Some(g) = cx.try_global::<GlobalMedia>() {
            return g.0.clone();
        }
        let services = services.clone();
        let store = cx.new(|cx| Self::new(services, cx));
        cx.set_global(GlobalMedia(store.clone()));
        store
    }

    #[allow(clippy::too_many_lines, reason = "one short loader per kind of media")]
    fn new(services: Services, cx: &mut Context<Self>) -> Self {
        let (tx, rx) = flume::unbounded::<MediaEvent>();
        let thumbs = {
            let fs = Arc::clone(&services.fs);
            let tx = tx.clone();
            Loader::new("thumbnail", 3, move |key: &MediaKey| {
                #[cfg(test)]
                THUMBNAIL_LOADS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                let thumb = thumb_cache()
                    .load(&key.thumb_key(), || decode_file_thumbnail(fs.as_ref(), key));
                let _ = tx.send(MediaEvent::Loaded(key.clone(), thumb));
            })
        };
        let designs = {
            let fs = Arc::clone(&services.fs);
            let shell = Arc::clone(&services.shell);
            let tx = tx.clone();
            Loader::new("design-thumbnail", 2, move |key: &MediaKey| {
                let thumb = thumb_cache().load(&key.thumb_key(), || {
                    let ext = key.path.extension()?.to_str()?.to_ascii_lowercase();
                    crate::design_preview::render(
                        fs.as_ref(),
                        shell.as_ref(),
                        &key.path,
                        &ext,
                        key.px,
                        false,
                    )
                });
                let _ = tx.send(MediaEvent::Loaded(key.clone(), thumb));
            })
        };
        let folders = {
            let fs = Arc::clone(&services.fs);
            let tx = tx.clone();
            Loader::new("folder-preview", 2, move |key: &MediaKey| {
                let result = load_folder_cover(fs.as_ref(), key);
                let _ = tx.send(MediaEvent::FolderLoaded(key.clone(), result));
            })
        };
        let icons = {
            let shell = Arc::clone(&services.shell);
            let tx = tx.clone();
            Loader::new("system-icon", 1, move |key: &MediaKey| {
                let icon = match key.type_icon_extension() {
                    Some(ext) => shell.type_icon(ext),
                    None => shell.file_icon(&key.path, SYSTEM_ICON_SIZE),
                };
                let _ = tx.send(MediaEvent::Loaded(key.clone(), icon));
            })
        };
        let videos = {
            let shell = Arc::clone(&services.shell);
            let tx = tx.clone();
            // Videos Windows had no thumbnail for: not asked again this run (each try can take
            // seconds, and a broken file stays broken). A changed file has a new key. Not when the
            // host couldn't be asked at all: that's not the file's doing.
            let failed: Arc<parking_lot::Mutex<HashSet<ThumbKey>>> = Arc::default();
            // One at a time: the host makes them one by one anyway.
            Loader::new("video-thumbnail", 1, move |key: &MediaKey| {
                let thumb_key = key.thumb_key();
                let thumb = if failed.lock().contains(&thumb_key) {
                    None
                } else {
                    let mut unavailable = false;
                    let made = thumb_cache().load(&thumb_key, || {
                        shell
                            .video_thumbnail(&key.path, key.px.max(1))
                            .unwrap_or_else(|_| {
                                unavailable = true;
                                None
                            })
                    });
                    if unavailable {
                        let _ = tx.send(MediaEvent::Unavailable(key.clone()));
                        return;
                    }
                    if made.is_none() {
                        failed.lock().insert(thumb_key);
                    }
                    made
                };
                let _ = tx.send(MediaEvent::Loaded(key.clone(), thumb));
            })
        };
        let pdfs = {
            let shell = Arc::clone(&services.shell);
            let tx = tx.clone();
            // Rendered in the thumbnail host, like videos: a damaged file can stall or crash the
            // renderer, and the host is ended after a timeout. A failed or unsupported file
            // (encrypted, damaged) stays a type icon: the store remembers the `None`. A host that
            // can't be asked at all says nothing about the file, so nothing is remembered.
            Loader::new("pdf-thumbnail", 2, move |key: &MediaKey| {
                let mut unavailable = false;
                let thumb = thumb_cache().load(&key.thumb_key(), || {
                    shell
                        .pdf_thumbnail(&key.path, key.px.max(1))
                        .unwrap_or_else(|_| {
                            unavailable = true;
                            None
                        })
                });
                if unavailable {
                    let _ = tx.send(MediaEvent::Unavailable(key.clone()));
                    return;
                }
                let _ = tx.send(MediaEvent::Loaded(key.clone(), thumb));
            })
        };
        thumb_cache().count_in_background();
        let task = cx.spawn(async move |this, cx| {
            while let Ok(event) = rx.recv_async().await {
                if this.update(cx, |this, cx| this.handle(event, cx)).is_err() {
                    break;
                }
            }
        });
        Self {
            services,
            cache: HashMap::new(),
            order: VecDeque::new(),
            bytes: 0,
            thumbs,
            designs,
            folders,
            folder_checks: HashMap::new(),
            folder_timer: None,
            picker_wanted: Vec::new(),
            icons,
            videos,
            pdfs,
            last_wanted: Vec::new(),
            main_wanted: Vec::new(),
            side_wanted: Vec::new(),
            local_disk: HashMap::new(),
            local_pending: HashSet::new(),
            tx,
            _task: task,
        }
    }

    fn handle(&mut self, event: MediaEvent, cx: &mut Context<Self>) {
        match event {
            MediaEvent::FolderLoaded(key, result) => {
                self.folders.acknowledge(&key);
                if !self.record_folder_cover(key, result, cx) {
                    return;
                }
            }
            MediaEvent::Loaded(key, thumb) => {
                // Tell the queue the result was taken (it's redone only if evicted and requested
                // again).
                match key.kind {
                    MediaKind::Thumbnail => self.thumbs.acknowledge(&key),
                    MediaKind::Design => self.designs.acknowledge(&key),
                    MediaKind::FolderPreview => self.folders.acknowledge(&key),
                    MediaKind::SystemIcon => self.icons.acknowledge(&key),
                    MediaKind::Video => self.videos.acknowledge(&key),
                    MediaKind::Pdf => self.pdfs.acknowledge(&key),
                }
                self.insert(key, thumb);
                self.evict(cx);
            }
            MediaEvent::Unavailable(key) => {
                match key.kind {
                    MediaKind::Pdf => self.pdfs.acknowledge(&key),
                    _ => self.videos.acknowledge(&key),
                }
                // Asked again with the next change of what's wanted.
                self.last_wanted.clear();
            }
            MediaEvent::LocalDisk(root, local) => {
                self.local_pending.remove(&root);
                self.local_disk.insert(root, local);
            }
        }
        cx.notify();
    }

    fn record_folder_cover(
        &mut self,
        key: MediaKey,
        result: Option<(MediaKey, Thumbnail)>,
        cx: &mut Context<Self>,
    ) -> bool {
        let (source, image) = result.unzip();
        let same = self
            .folder_checks
            .get(&key)
            .is_some_and(|(_, old)| *old == source);
        self.folder_checks
            .insert(key.clone(), (Instant::now(), source));
        if self.folder_checks.len() > FOLDER_CACHE_MAX
            && let Some(expired) = self
                .folder_checks
                .iter()
                .filter(|(candidate, _)| !self.last_wanted.contains(candidate))
                .min_by_key(|(_, (at, _))| *at)
                .map(|(candidate, _)| candidate.clone())
        {
            self.remove_image(&expired, cx);
            self.folder_checks.remove(&expired);
        }
        if same && self.cache.contains_key(&key) {
            return false;
        }
        let changed = image.is_some() || self.cache.get(&key).is_some_and(Option::is_some);
        self.remove_image(&key, cx);
        self.insert(key, image);
        self.evict(cx);
        changed
    }

    fn remove_image(&mut self, key: &MediaKey, cx: &mut App) {
        self.order.retain(|existing| existing != key);
        if let Some(Some(image)) = self.cache.remove(key) {
            self.bytes = self.bytes.saturating_sub(image_bytes(&image));
            drop_image_later(image, cx);
        }
    }

    fn insert(&mut self, key: MediaKey, thumb: Option<Thumbnail>) {
        let size = thumb.as_ref().map_or(0, |t| t.rgba.len());
        let image = thumb.and_then(to_render_image);
        if self.cache.insert(key.clone(), image).is_none() {
            self.order.push_back(key);
            self.bytes += size;
        }
    }

    /// Frees the least recently used decoded images over the budget, except the wanted ones.
    fn evict(&mut self, cx: &mut App) {
        if self.bytes <= CACHE_BUDGET {
            return;
        }
        let wanted: HashSet<&MediaKey> = self.last_wanted.iter().collect();
        let mut kept = VecDeque::new();
        while self.bytes > CACHE_BUDGET {
            let Some(key) = self.order.pop_front() else {
                break;
            };
            if wanted.contains(&key) {
                kept.push_back(key);
                continue;
            }
            self.folder_checks.remove(&key);
            if let Some(Some(image)) = self.cache.remove(&key) {
                self.bytes = self.bytes.saturating_sub(image_bytes(&image));
                // Remove from every window's GPU atlas; dropping the reference alone leaves the
                // texture in video memory.
                crate::media::drop_image_later(image, cx);
            }
        }
        // Still on screen: back at the old end, in the same order.
        while let Some(key) = kept.pop_back() {
            self.order.push_front(key);
        }
    }

    /// Loaded thumbnails and icons (for the benchmark report).
    pub(crate) fn loaded_count(&self) -> usize {
        self.cache.values().filter(|v| v.is_some()).count()
    }

    /// Loaded entries (tests).
    #[cfg(test)]
    pub(crate) fn loaded(&self) -> Vec<(PathBuf, MediaKind)> {
        let mut v: Vec<_> = self
            .cache
            .iter()
            .filter(|(_, img)| img.is_some())
            .map(|(k, _)| (k.path.clone(), k.kind))
            .collect();
        v.sort_by(|a, b| a.0.cmp(&b.0));
        v
    }

    /// Frees every decoded image and forgets what was wanted, like scrolling far away and back.
    /// Used when the last window closes, and by tests.
    pub(crate) fn drop_decoded(&mut self, cx: &mut App) {
        for (_, image) in self.cache.drain() {
            if let Some(image) = image {
                crate::media::drop_image_later(image, cx);
            }
        }
        self.cache.shrink_to_fit();
        self.order = VecDeque::new();
        self.bytes = 0;
        self.main_wanted = Vec::new();
        self.folder_checks.clear();
        self.folder_timer = None;
        self.picker_wanted.clear();
        self.folders.set_wanted(Vec::new());
        self.side_wanted = Vec::new();
        self.last_wanted = Vec::new();
    }

    /// Decoded bytes held (tests).
    #[cfg(test)]
    pub(crate) const fn decoded_bytes(&self) -> usize {
        self.bytes
    }

    /// With no window open: frees decoded images and the in-memory compressed thumbnails. The
    /// disk cache stays, so the next window gets its thumbnails back without decoding again.
    pub(crate) fn release_all(cx: &mut App) {
        if let Some(store) = cx.try_global::<GlobalMedia>().map(|g| g.0.clone()) {
            store.update(cx, |store, cx| store.drop_decoded(cx));
        }
        thumb_cache().release_memory();
    }

    /// Loaded image (`None` if failed or not loaded yet).
    pub(crate) fn get(&self, key: &MediaKey) -> Option<Arc<RenderImage>> {
        self.cache.get(key).cloned().flatten()
    }

    /// Like [`Self::get`], but while a thumbnail isn't loaded at this size yet, the same file's
    /// thumbnail at the closest other size (after an icon size change the grid keeps its pictures
    /// instead of blinking to type icons).
    pub(crate) fn get_or_nearby(&self, key: &MediaKey) -> Option<Arc<RenderImage>> {
        if let Some(found) = self.cache.get(key) {
            return found.clone();
        }
        if !key.kind.is_picture() {
            return None;
        }
        let mut others: Vec<u32> = SOURCE_SIZES.into_iter().filter(|&s| s != key.px).collect();
        others.sort_by_key(|&s| s.abs_diff(key.px));
        let mut probe = key.clone();
        others.into_iter().find_map(|px| {
            probe.px = px;
            self.cache.get(&probe).cloned().flatten()
        })
    }

    /// Whether this folder can get thumbnails and system icons. The first time a drive is seen this
    /// returns false, and a redraw follows once the background check finishes (drives are never
    /// probed on the UI thread).
    pub(crate) fn media_allowed(&mut self, dir: &Path) -> bool {
        let Some(root) = drive_root(dir) else {
            return false;
        };
        if let Some(&local) = self.local_disk.get(&root) {
            return local;
        }
        if self.local_pending.insert(root.clone()) {
            let shell = Arc::clone(&self.services.shell);
            let tx = self.tx.clone();
            let spawned = std::thread::Builder::new()
                .name("local-disk".into())
                .spawn(move || {
                    let local = shell.is_local_disk(&root);
                    let _ = tx.send(MediaEvent::LocalDisk(root, local));
                });
            if let Err(err) = spawned {
                log::error!("cannot spawn thread: {err}");
            }
        }
        false
    }

    /// Already probed and known to be a network location (thumbnails there load only with "Show
    /// thumbnails on network locations" on). Still-probing locations count as not remote (redraws
    /// when done).
    pub(crate) fn known_remote(&mut self, dir: &Path) -> bool {
        match drive_root(dir) {
            // Drive letter: probed and not local (mapped network drive)
            Some(root) => self.local_disk.get(&root) == Some(&false),
            // \\server\share is always remote
            None => matches!(
                dir.components().next(),
                Some(Component::Prefix(p))
                    if matches!(p.kind(), std::path::Prefix::UNC(..) | std::path::Prefix::VerbatimUNC(..))
            ),
        }
    }

    /// Items the main list needs now (in priority order). Already cached ones are skipped; ones
    /// with a compressed copy in memory are decoded right away while that stays within a few
    /// milliseconds, so scrolling back shows them in the same frame.
    pub(crate) fn want(&mut self, keys: Vec<MediaKey>, cx: &mut Context<Self>) {
        if keys == self.main_wanted {
            return;
        }
        let start = Instant::now();
        let mut decoded = false;
        for key in &keys {
            if start.elapsed() > SYNC_DECODE {
                break;
            }
            if !key.kind.is_picture()
                || key.kind == MediaKind::FolderPreview
                || self.cache.contains_key(key)
            {
                continue;
            }
            if let Some(thumb) = thumb_cache()
                .in_memory(&key.thumb_key())
                .and_then(|bytes| arke_core::thumb_cache::decode(&bytes))
            {
                self.insert(key.clone(), Some(thumb));
                decoded = true;
            }
        }
        self.main_wanted = keys;
        self.apply_wanted();
        self.schedule_folder_check(cx);
        // Not now: this runs while a window draws, and `drop_image` skips the window being
        // updated, so its GPU atlas would keep every freed thumbnail.
        if decoded {
            let this = cx.entity();
            cx.defer(move |cx| this.update(cx, |this, cx| this.evict(cx)));
        }
    }

    /// Items for the side column: queued after the main list and never cancel it.
    pub(crate) fn want_side(&mut self, keys: Vec<MediaKey>) {
        if keys == self.side_wanted {
            return;
        }
        self.side_wanted = keys;
        self.apply_wanted();
    }

    pub(crate) fn want_picker(&mut self, keys: Vec<MediaKey>) {
        if keys != self.picker_wanted {
            self.picker_wanted = keys;
            self.apply_wanted();
        }
    }

    /// F5 also refreshes covers whose underlying image changed in place.
    pub(crate) fn refresh_folder_covers(&mut self, parent: &Path) {
        for (key, (at, _)) in &mut self.folder_checks {
            if key.path.parent() == Some(parent) {
                *at = Instant::now().checked_sub(FOLDER_RECHECK).unwrap_or(*at);
            }
        }
        self.queue_folders();
    }

    fn schedule_folder_check(&mut self, cx: &mut Context<Self>) {
        // Headless tests drive their executor until idle; they can refresh explicitly.
        if cfg!(test)
            || !self
                .main_wanted
                .iter()
                .any(|k| k.kind == MediaKind::FolderPreview)
        {
            self.folder_timer = None;
        } else if self.folder_timer.is_none() {
            self.folder_timer = Some(cx.spawn(async move |this, cx| {
                loop {
                    cx.background_executor().timer(FOLDER_RECHECK).await;
                    if this.update(cx, |this, _| this.queue_folders()).is_err() {
                        break;
                    }
                }
            }));
        }
    }

    fn queue_folders(&self) {
        let now = Instant::now();
        let wanted =
            self.main_wanted
                .iter()
                .filter(|key| {
                    key.kind == MediaKind::FolderPreview
                        && self.folder_checks.get(*key).is_none_or(|(at, _)| {
                            now.saturating_duration_since(*at) >= FOLDER_RECHECK
                        })
                })
                .cloned()
                .collect();
        self.folders.set_wanted(wanted);
    }

    fn apply_wanted(&mut self) {
        let keys: Vec<MediaKey> = self
            .picker_wanted
            .iter()
            .chain(self.main_wanted.iter())
            .chain(self.side_wanted.iter())
            .cloned()
            .collect();
        if keys == self.last_wanted {
            return;
        }
        let (mut thumbs, mut designs, mut icons, mut videos, mut pdfs) =
            (Vec::new(), Vec::new(), Vec::new(), Vec::new(), Vec::new());
        for key in &keys {
            if self.cache.contains_key(key) {
                continue;
            }
            match key.kind {
                MediaKind::Thumbnail => thumbs.push(key.clone()),
                MediaKind::Design => designs.push(key.clone()),
                MediaKind::FolderPreview => {}
                MediaKind::SystemIcon => icons.push(key.clone()),
                MediaKind::Video => videos.push(key.clone()),
                MediaKind::Pdf => pdfs.push(key.clone()),
            }
        }
        self.thumbs.set_wanted(thumbs);
        self.designs.set_wanted(designs);
        self.icons.set_wanted(icons);
        self.videos.set_wanted(videos);
        self.pdfs.set_wanted(pdfs);
        // Move used entries to the recent end so visible thumbnails aren't evicted.
        for key in &keys {
            if self.cache.get(key).is_some_and(Option::is_some)
                && let Some(pos) = self.order.iter().position(|k| k == key)
                && let Some(k) = self.order.remove(pos)
            {
                self.order.push_back(k);
            }
        }
        self.last_wanted = keys;
        self.queue_folders();
    }
}

/// True for regular local content whose image or embedded preview we can try to read.
pub(crate) fn cover_candidate(entry: &Entry) -> bool {
    !entry.is_hidden()
        && (can_thumbnail(entry)
            || (entry.kind == EntryKind::File
                && entry.size > 0
                && !entry.is_cloud_placeholder()
                && matches!(entry.extension(), "psd" | "cdr")))
}

fn decode_file_thumbnail(fs: &dyn Fs, key: &MediaKey) -> Option<Thumbnail> {
    let px = key.px.max(1);
    match key
        .path
        .extension()
        .and_then(|ext| ext.to_str())
        .map(str::to_ascii_lowercase)
        .as_deref()
    {
        Some(ext @ ("psd" | "cdr")) => decode_design_thumbnail(fs.open(&key.path).ok()?, ext, px),
        _ => decode_thumbnail(&fs.read(&key.path, MAX_THUMBNAIL_SOURCE).ok()?, px).ok(),
    }
}

fn is_leaf(name: &str) -> bool {
    let mut parts = Path::new(name).components();
    matches!(parts.next(), Some(Component::Normal(_))) && parts.next().is_none()
}

fn load_folder_cover(fs: &dyn Fs, key: &MediaKey) -> Option<(MediaKey, Thumbnail)> {
    let try_entry = |entry: &Entry| {
        if !cover_candidate(entry) {
            return None;
        }
        let media = MediaKey::cover_file(key.path.join(&*entry.name), entry, key.px);
        let thumb = thumb_cache().load(&media.thumb_key(), || decode_file_thumbnail(fs, &media))?;
        Some((media, thumb))
    };
    if let Some(name) = &key.cover
        && is_leaf(name)
        && let Ok(entry) = fs.stat(&key.path.join(&**name))
        && let Some(thumb) = try_entry(&entry)
    {
        return Some(thumb);
    }

    fs.read_dir(&key.path)
        .ok()?
        .filter_map(Result::ok)
        .filter(|entry| key.cover.as_deref() != Some(entry.name.as_ref()))
        .find_map(|entry| try_entry(&entry))
}

fn image_bytes(image: &RenderImage) -> usize {
    let size = image.size(0);
    (size.width.0 as usize) * (size.height.0 as usize) * 4
}

/// Frees `image` from every window's GPU atlas once the update under way is done. GPUI leaves out
/// the window it is updating, and nearly everything runs inside one (rendering, key and mouse
/// handlers), so dropping it right away kept that window's copy in video memory: the preview pane
/// kept every picture it had shown, about 7 MB each.
pub(crate) fn drop_image_later(image: Arc<RenderImage>, cx: &mut App) {
    cx.defer(move |cx| cx.drop_image(image, None));
}

#[cfg(test)]
mod dark_mono_tests {
    use super::{MenuIcon, is_dark_mono};
    use gpui::RenderImage;
    use std::sync::Arc;

    /// BGRA pixels from (b, g, r, a) tuples.
    fn px(list: &[[u8; 4]]) -> Vec<u8> {
        list.concat()
    }

    #[test]
    fn dark_gray_glyph_is_mono() {
        assert!(is_dark_mono(&px(&[
            [20, 20, 20, 255],
            [30, 30, 30, 255],
            [0, 0, 0, 0]
        ])));
    }

    #[test]
    fn colored_icon_is_not_mono() {
        assert!(!is_dark_mono(&px(&[
            [200, 120, 30, 255],
            [20, 20, 20, 255]
        ])));
        assert!(!is_dark_mono(&px(&[[30, 30, 90, 255]])));
    }

    #[test]
    fn gray_antialiased_edges_stay_mono() {
        assert!(is_dark_mono(&px(&[
            [10, 10, 10, 255],
            [60, 60, 60, 128],
            [90, 90, 90, 40],
            [0, 0, 0, 0],
        ])));
    }

    #[test]
    fn empty_or_transparent_is_not_mono() {
        assert!(!is_dark_mono(&[]));
        assert!(!is_dark_mono(&px(&[[0, 0, 0, 0], [5, 5, 5, 0]])));
    }

    #[test]
    fn light_gray_glyph_is_not_mono() {
        assert!(!is_dark_mono(&px(&[[220, 220, 220, 255]])));
    }

    #[test]
    fn twin_keeps_alpha_and_changes_color() {
        let buffer =
            image::RgbaImage::from_raw(2, 1, px(&[[10, 10, 10, 255], [0, 0, 0, 0]])).unwrap();
        let image = Arc::new(RenderImage::new(vec![image::Frame::new(buffer)]));
        let icon = MenuIcon::new(image);
        let twin = icon.light_on_dark.as_ref().expect("dark glyph gets a twin");
        let bytes = twin.as_bytes(0).unwrap();
        assert_eq!([bytes[3], bytes[7]], [255, 0]);
        assert!(bytes[0] > 100);
        // The original is untouched.
        assert_eq!(icon.original().as_bytes(0).unwrap()[0], 10);
    }
}

#[cfg(test)]
mod folder_cover_tests {
    use super::{MediaKey, load_folder_cover};
    use arke_core::Fs;
    use arke_core::fake::FakeFs;
    use std::path::PathBuf;
    use std::sync::Arc;

    #[test]
    fn folder_uses_the_saved_cover_and_recovers_when_it_is_gone() {
        let fs = FakeFs::default();
        let path = PathBuf::from("C:/test-folder-cover");
        fs.insert_dir(&path, Vec::new());
        fs.add_file(&path, "damaged.png", 4);
        fs.set_content(path.join("damaged.png"), b"oops".to_vec());

        for (name, color) in [("first.png", 20), ("chosen.png", 220)] {
            let mut bytes = std::io::Cursor::new(Vec::new());
            image::RgbImage::from_pixel(3, 3, image::Rgb([color, 128, 128]))
                .write_to(&mut bytes, image::ImageFormat::Png)
                .unwrap();
            let bytes = bytes.into_inner();
            fs.add_file(&path, name, bytes.len() as u64);
            fs.set_content(path.join(name), bytes);
        }

        let entry = fs.stat(&path).unwrap();
        let auto = MediaKey::folder(path.clone(), &entry, 96, None);
        let chosen = MediaKey::folder(path.clone(), &entry, 96, Some(Arc::from("chosen.png")));
        assert_eq!(
            load_folder_cover(&fs, &auto).unwrap().0.path,
            path.join("first.png")
        );
        assert_eq!(
            load_folder_cover(&fs, &chosen).unwrap().0.path,
            path.join("chosen.png")
        );
        fs.remove(&path, "chosen.png");
        assert_eq!(
            load_folder_cover(&fs, &chosen).unwrap().0.path,
            path.join("first.png")
        );
        fs.remove(&path, "first.png");
        assert!(load_folder_cover(&fs, &chosen).is_none());
    }
}
