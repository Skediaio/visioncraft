//! The asset store: library files (JSON indexes, GLB models, texture images, HDR skies,
//! thumbnails) loaded asynchronously by path relative to a library base, kept in memory.
//!
//! Where the bytes come from: on the web `fetch` from `./assets/` beside the page (the `?assets=`
//! query parameter or `window.VC_ASSETS` override it); natively a folder from `--assets <dir>` or
//! `VISIONCRAFT_ASSETS`, else the first of `./assets`, `assets` beside the AppImage, beside the
//! executable and in the per-user data folder that has a catalogue, read on background threads.
//! Decoding happens off the frame: natively on those threads (the `image` crate); on the web the
//! browser decodes JPEG and PNG (`createImageBitmap` and a canvas), HDR is decoded by `image` in an
//! async task. Only the GPU upload runs on the frame, inside a time budget.
//!
//! What is wanted first is decided by a priority queue (a distance in metres, lower first); what
//! stays resident by an LRU over the renderer's `texture_bytes` against a cap.

use crate::gltf_load::{self, Glb};
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use visioncraft_render::bc::{BcKind, Compressed};
use visioncraft_render::{ColorSpace, Renderer, TextureDesc, TextureId, UploadJob};

pub struct Rgba {
    pub w: u32,
    pub h: u32,
    /// The pixels; empty once `bc` holds them compressed.
    pub px: Vec<u8>,
    /// Block-compressed with its mips (natively, on a device with BC formats).
    pub bc: Option<Arc<Compressed>>,
}

impl Rgba {
    pub fn new(w: u32, h: u32, px: Vec<u8>) -> Self {
        Self { w, h, px, bc: None }
    }

    /// GPU memory once uploaded.
    pub fn gpu_bytes(&self) -> u64 {
        self.bc
            .as_ref()
            .map_or_else(|| texture_cost(self.w, self.h), |c| c.bytes())
    }
}

/// The BC kind of a library material map, by its file name (`materials/<id>/[<tier>/]<map>.jpg`):
/// colour BC1, packed occlusion-roughness-metallic BC1, normal BC5, height BC4.
pub fn bc_kind_of(path: &str) -> Option<BcKind> {
    if !path.starts_with("materials/") {
        return None;
    }
    let file = path.rsplit('/').next()?;
    Some(match file.split('.').next()? {
        "basecolor" | "orm" => BcKind::Rgb,
        "normal" => BcKind::Normal,
        "height" => BcKind::Gray,
        _ => return None,
    })
}

pub struct HdrData {
    pub w: u32,
    pub h: u32,
    pub rgb: Vec<f32>,
}

pub struct GlbData {
    pub glb: Glb,
    /// Decoded images, parallel to `glb.images`.
    pub images: Vec<Rgba>,
}

pub enum Loaded {
    Bytes(Vec<u8>),
    Image(Rgba),
    Glb(GlbData),
    Hdr(HdrData),
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Key {
    /// Raw file (the JSON indexes).
    Bytes(String),
    /// A texture for the renderer; `srgb` and `repeat` are part of the identity.
    Image {
        path: String,
        srgb: bool,
        repeat: bool,
    },
    Glb(String),
    Hdr(String),
    /// A decoded image for the UI (thumbnails); never uploaded to the renderer.
    Thumb(String),
}

impl Key {
    pub fn path(&self) -> &str {
        match self {
            Key::Bytes(p) | Key::Glb(p) | Key::Hdr(p) | Key::Thumb(p) => p,
            Key::Image { path, .. } => path,
        }
    }
}

// ---- time ----

#[cfg(not(target_arch = "wasm32"))]
pub fn now_ms() -> f64 {
    use std::sync::OnceLock;
    use std::time::Instant;
    static START: OnceLock<Instant> = OnceLock::new();
    START.get_or_init(Instant::now).elapsed().as_secs_f64() * 1000.0
}

/// `performance.now()` in the page and in a worker (each its own origin), else the date.
#[cfg(target_arch = "wasm32")]
pub fn now_ms() -> f64 {
    js_sys::Reflect::get(&js_sys::global(), &"performance".into())
        .ok()
        .and_then(|p| {
            let now = js_sys::Reflect::get(&p, &"now".into()).ok()?;
            js_sys::Function::from(now).call0(&p).ok()?.as_f64()
        })
        .unwrap_or_else(js_sys::Date::now)
}

/// A per-frame time allowance for GPU uploads. At least one upload always happens per frame.
pub struct Budget {
    start: f64,
    limit_ms: f64,
}

impl Budget {
    pub fn new(limit_ms: f64) -> Self {
        Self {
            start: now_ms(),
            limit_ms,
        }
    }

    pub fn spent(&self) -> bool {
        now_ms() - self.start >= self.limit_ms
    }
}

// ---- queue and LRU (pure) ----

/// What is wanted, nearest first. A key asked for twice keeps its smaller (more urgent) priority.
#[derive(Default)]
pub struct Queue {
    items: Vec<(Key, f32)>,
}

impl Queue {
    pub fn push(&mut self, key: Key, priority: f32) {
        match self.items.iter_mut().find(|e| e.0 == key) {
            Some(e) => e.1 = e.1.min(priority),
            None => self.items.push((key, priority)),
        }
    }

    /// The most urgent entry; equal priorities leave in the order they came.
    pub fn pop(&mut self) -> Option<(Key, f32)> {
        let best = (0..self.items.len())
            .min_by(|&a, &b| self.items[a].1.total_cmp(&self.items[b].1).then(a.cmp(&b)))?;
        Some(self.items.remove(best))
    }

    pub fn len(&self) -> usize {
        self.items.len()
    }

    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    pub fn contains(&self, key: &Key) -> bool {
        self.items.iter().any(|e| &e.0 == key)
    }

    fn remove_path(&mut self, path: &str) {
        self.items.retain(|e| e.0.path() != path);
    }
}

/// How urgent a model LOD is: its distance to the camera in metres. The coarsest level (what is
/// shown while a finer one loads) gets a head start over finer levels that are further away.
pub fn priority(distance_m: f32, lod: usize, coarsest: usize) -> f32 {
    let rank = if lod == coarsest { 0.0 } else { 20.0 };
    distance_m + rank + 5.0 * lod as f32
}

/// Resident things with their size and the tick they were last used.
#[derive(Default)]
pub struct Lru {
    entries: HashMap<Key, (u64, u64)>,
    pub total: u64,
}

impl Lru {
    pub fn insert(&mut self, key: Key, bytes: u64, tick: u64) {
        if let Some((old, _)) = self.entries.insert(key, (bytes, tick)) {
            self.total -= old;
        }
        self.total += bytes;
    }

    pub fn touch(&mut self, key: &Key, tick: u64) {
        if let Some(e) = self.entries.get_mut(key) {
            e.1 = tick;
        }
    }

    pub fn remove(&mut self, key: &Key) {
        if let Some((bytes, _)) = self.entries.remove(key) {
            self.total -= bytes;
        }
    }

    pub fn contains(&self, key: &Key) -> bool {
        self.entries.contains_key(key)
    }

    fn bytes(&self, key: &Key) -> Option<u64> {
        self.entries.get(key).map(|e| e.0)
    }

    /// Least recently used entries whose path passes `which`, oldest first, until `to_free`
    /// bytes are covered, recent use or not.
    pub fn victims_where(&self, to_free: u64, which: impl Fn(&str) -> bool) -> Vec<Key> {
        let mut old: Vec<(&Key, &(u64, u64))> = self
            .entries
            .iter()
            .filter(|(k, _)| which(k.path()))
            .collect();
        old.sort_by_key(|(k, (_, t))| (*t, k.path().to_string()));
        let (mut freed, mut out) = (0, Vec::new());
        for (k, (bytes, _)) in old {
            if freed >= to_free {
                break;
            }
            freed += bytes;
            out.push(k.clone());
        }
        out
    }

    /// Least recently used entries, oldest first, until `to_free` bytes are covered. Entries used
    /// at `protect_from` or later are never chosen, so what is on screen stays.
    pub fn victims(&self, to_free: u64, protect_from: u64) -> Vec<Key> {
        let mut old: Vec<(&Key, &(u64, u64))> = self
            .entries
            .iter()
            .filter(|(_, (_, t))| *t < protect_from)
            .collect();
        old.sort_by_key(|(k, (_, t))| (*t, k.path().to_string()));
        let (mut freed, mut out) = (0, Vec::new());
        for (k, (bytes, _)) in old {
            if freed >= to_free {
                break;
            }
            freed += bytes;
            out.push(k.clone());
        }
        out
    }
}

/// Whether `path` is `tiers.json` or one of the higher-tier files it lists (`.../2k/...`,
/// `sky_4k.hdr`, `lod0_2k.glb`).
pub fn is_tier_file(path: &str) -> bool {
    path == "tiers.json"
        || ["/2k/", "/4k/", "_2k.", "_4k."]
            .iter()
            .any(|t| path.contains(t))
}

/// Whether `bytes` more fit under the cap with some room to spare (a higher tier is only asked
/// for then: eviction takes it back to the base tier, never below).
impl AssetStore {
    /// Bytes the store holds of files whose path passes `which`.
    pub fn held_bytes(&self, which: impl Fn(&str) -> bool) -> u64 {
        self.lru
            .entries
            .iter()
            .filter(|(k, _)| which(k.path()))
            .map(|(_, v)| v.0)
            .sum()
    }

    pub fn fits(&self, bytes: u64) -> bool {
        // The renderer's own count includes what the store does not hold (plant atlases,
        // impostors), so a tier never pushes the GPU over the cap.
        self.lru.total.max(self.texture_bytes) + bytes <= self.cap_bytes / 100 * 85
    }
}

/// The renderer's texture memory that grows with what is loaded (material maps, model
/// pictures, plant atlases, impostors, terrain), which the cap is about. The render targets and
/// shadow maps grow with the canvas and the quality instead: counting them made a large canvas
/// at ULTRA in the browser (700 MB cap) look over the cap with the scene half loaded, and the
/// models near the camera stayed at their coarsest level.
pub fn content_texture_bytes(r: &Renderer) -> u64 {
    r.stats()
        .texture_breakdown
        .iter()
        .filter(|(k, _)| matches!(*k, "textures" | "impostors" | "terrain"))
        .map(|(_, b)| *b)
        .sum()
}

/// Memory of an RGBA8 texture with its mip chain.
pub fn texture_cost(w: u32, h: u32) -> u64 {
    u64::from(w) * u64::from(h) * 4 * 4 / 3
}

// ---- input/output per platform ----

fn safe_path(path: &str) -> Result<(), String> {
    let bad = path.starts_with('/')
        || path.contains('\\')
        || path.contains(':')
        || path.split('/').any(|c| c == "..");
    if bad {
        Err(format!("`{path}` is not a library path"))
    } else {
        Ok(())
    }
}

#[cfg(not(target_arch = "wasm32"))]
mod io {
    use super::{Rgba, safe_path};
    use std::ffi::OsString;
    use std::path::{Path, PathBuf};
    use std::sync::Arc;

    /// The library folder as chosen ([`pick`]): the folder files are read from, and every
    /// folder that was a candidate for it, in order, for the notice when the catalogue is
    /// missing.
    pub struct Choice {
        pub dir: PathBuf,
        pub looked_in: Vec<PathBuf>,
    }

    pub type Base = Arc<Choice>;

    /// What the library folder is chosen from: the command line and the environment as the
    /// program gets them (`Sources::read`), apart from reading them, so [`pick`] is tested
    /// without either.
    pub struct Sources {
        /// The command line (`std::env::args`).
        pub args: Vec<String>,
        /// `VISIONCRAFT_ASSETS`.
        pub assets_env: Option<OsString>,
        /// `APPIMAGE`: the `.AppImage` file the program runs from, set by its runtime.
        pub appimage: Option<OsString>,
        /// `XDG_DATA_HOME` (Linux).
        pub xdg_data_home: Option<OsString>,
        /// `HOME`: the default data folder is `~/.local/share` under it (Linux).
        pub home: Option<OsString>,
        /// The executable (`std::env::current_exe`).
        pub exe: Option<PathBuf>,
    }

    impl Sources {
        /// The command line and the environment as the program gets them.
        fn read() -> Self {
            let var = |name| std::env::var_os(name);
            // The XDG folders are a Linux convention; elsewhere no folder is a candidate.
            let linux = cfg!(target_os = "linux");
            Self {
                args: std::env::args().collect(),
                assets_env: var("VISIONCRAFT_ASSETS"),
                appimage: var("APPIMAGE"),
                xdg_data_home: if linux { var("XDG_DATA_HOME") } else { None },
                home: if linux { var("HOME") } else { None },
                exe: std::env::current_exe().ok(),
            }
        }

        /// The folder given: `--assets <dir>`, else `VISIONCRAFT_ASSETS`.
        fn given(&self) -> Option<PathBuf> {
            self.args
                .iter()
                .position(|a| a == "--assets")
                .and_then(|i| self.args.get(i + 1))
                .map(PathBuf::from)
                .or_else(|| env_path(&self.assets_env))
        }

        /// The per-user data folder: `XDG_DATA_HOME` when it names an absolute folder (the XDG
        /// base directory specification ignores anything else), else `~/.local/share`.
        fn data_dir(&self) -> Option<PathBuf> {
            if let Some(d) = env_path(&self.xdg_data_home).filter(|d| d.is_absolute()) {
                return Some(d);
            }
            env_path(&self.home).map(|h| h.join(".local/share"))
        }
    }

    /// An environment value as a folder: unset or empty is none.
    fn env_path(v: &Option<OsString>) -> Option<PathBuf> {
        v.as_ref().filter(|v| !v.is_empty()).map(PathBuf::from)
    }

    /// `assets` in the folder of `file`.
    fn beside(file: Option<&Path>) -> Option<PathBuf> {
        Some(file?.parent()?.join("assets"))
    }

    /// The folders that may hold the library when none is given, in the order they are looked
    /// at: `./assets`; beside the AppImage file (its runtime mounts the executable in a
    /// read-only squashfs, so the library cannot be beside that); beside the executable; in
    /// the per-user data folder.
    pub fn searched(s: &Sources) -> Vec<PathBuf> {
        let mut out = vec![PathBuf::from("assets")];
        out.extend(beside(env_path(&s.appimage).as_deref()));
        out.extend(beside(s.exe.as_deref()));
        out.extend(s.data_dir().map(|d| d.join("visioncraft").join("assets")));
        out
    }

    /// Decides the library folder. A folder given (`--assets <dir>`, else `VISIONCRAFT_ASSETS`)
    /// is taken as it is, without a catalogue too, so the notice names it. Else the first of
    /// [`searched`] that has a catalogue (`has_catalog`); with none, `./assets`, so the notice
    /// names that.
    pub fn pick(s: &Sources, has_catalog: impl Fn(&Path) -> bool) -> Choice {
        if let Some(dir) = s.given() {
            return Choice {
                dir: dir.clone(),
                looked_in: vec![dir],
            };
        }
        let looked_in = searched(s);
        let dir = looked_in
            .iter()
            .find(|p| has_catalog(p))
            .cloned()
            .unwrap_or_else(|| PathBuf::from("assets"));
        Choice { dir, looked_in }
    }

    /// The library folder: `--assets <dir>`, else `VISIONCRAFT_ASSETS`, else the first of
    /// `./assets`, beside the AppImage, beside the executable and in the per-user data folder
    /// that has a catalogue, else `./assets`.
    pub fn base() -> Base {
        Arc::new(pick(&Sources::read(), |p| p.join("catalog.json").is_file()))
    }

    /// Every folder that was a candidate for the library, in order (for the notice when the
    /// catalogue is missing).
    pub fn looked_in(b: &Base) -> Vec<String> {
        b.looked_in
            .iter()
            .map(|p| p.display().to_string())
            .collect()
    }

    pub fn describe(b: &Base) -> String {
        b.dir.display().to_string()
    }

    pub async fn read(base: &Base, path: &str) -> Result<Vec<u8>, String> {
        safe_path(path)?;
        std::fs::read(base.dir.join(path)).map_err(|e| format!("{path}: {e}"))
    }

    pub async fn decode(bytes: Vec<u8>) -> Result<Rgba, String> {
        let mut img = image::load_from_memory(&bytes).map_err(|e| e.to_string())?;
        // A JPEG's EXIF orientation (a phone's portrait shot is stored landscape and turned by
        // its tag): the pixels come as the picture is displayed, in the size `image_size` reports.
        let exif = visioncraft_core::underlay::image_orientation(&bytes);
        if let Some(turn) = image::metadata::Orientation::from_exif(exif) {
            img.apply_orientation(turn);
        }
        let rgba = img.into_rgba8();
        Ok(Rgba::new(rgba.width(), rgba.height(), rgba.into_raw()))
    }

    pub fn spawn(job: impl std::future::Future<Output = ()> + Send + 'static) {
        std::thread::spawn(move || pollster::block_on(job));
    }
}

#[cfg(target_arch = "wasm32")]
mod io {
    use super::{Rgba, safe_path};
    use wasm_bindgen::prelude::*;

    #[wasm_bindgen(inline_js = r#"
export function vc_base() {
  let b = new URLSearchParams(location.search).get('assets') || window.VC_ASSETS || './assets/';
  return b.endsWith('/') ? b : b + '/';
}
export async function vc_fetch(url) {
  const r = await fetch(url);
  if (!r.ok) throw new Error(r.status + ' ' + r.statusText);
  return new Uint8Array(await r.arrayBuffer());
}
// The browser decodes (off the main thread); the pixels come back through a canvas. A JPEG's
// EXIF orientation is applied (`imageOrientation` defaults to `from-image`; not passed, because
// engines that predate that value reject an unknown one and would fail every decode), so the
// pixels and their size are as the picture is displayed: what `image_size` reports.
export async function vc_decode(bytes) {
  const bmp = await createImageBitmap(new Blob([bytes]), { premultiplyAlpha: 'none', colorSpaceConversion: 'none' });
  const w = bmp.width, h = bmp.height;
  const c = typeof OffscreenCanvas !== 'undefined' ? new OffscreenCanvas(w, h) : Object.assign(document.createElement('canvas'), { width: w, height: h });
  const g = c.getContext('2d', { willReadFrequently: true });
  g.drawImage(bmp, 0, 0);
  bmp.close();
  return { w, h, data: g.getImageData(0, 0, w, h).data };
}
"#)]
    extern "C" {
        fn vc_base() -> String;
        #[wasm_bindgen(catch)]
        async fn vc_fetch(url: &str) -> Result<JsValue, JsValue>;
        #[wasm_bindgen(catch)]
        async fn vc_decode(bytes: js_sys::Uint8Array) -> Result<JsValue, JsValue>;
    }

    pub type Base = String;

    pub fn base() -> Base {
        vc_base()
    }

    pub fn describe(b: &Base) -> String {
        b.clone()
    }

    /// No candidates to list: the page's one folder is what the notice names.
    pub fn looked_in(_b: &Base) -> Vec<String> {
        Vec::new()
    }

    pub async fn read(base: &Base, path: &str) -> Result<Vec<u8>, String> {
        safe_path(path)?;
        let v = vc_fetch(&format!("{base}{path}"))
            .await
            .map_err(|e| format!("{path}: {}", js_err(&e)))?;
        Ok(js_sys::Uint8Array::new(&v).to_vec())
    }

    fn js_err(e: &JsValue) -> String {
        e.as_string()
            .or_else(|| {
                js_sys::Reflect::get(e, &"message".into())
                    .ok()
                    .and_then(|m| m.as_string())
            })
            .unwrap_or_else(|| "failed".into())
    }

    pub async fn decode(bytes: Vec<u8>) -> Result<Rgba, String> {
        let v = vc_decode(js_sys::Uint8Array::from(&bytes[..]))
            .await
            .map_err(|e| js_err(&e))?;
        let get = |k: &str| js_sys::Reflect::get(&v, &k.into()).map_err(|e| js_err(&e));
        let (w, h) = (
            get("w")?.as_f64().unwrap_or(0.0) as u32,
            get("h")?.as_f64().unwrap_or(0.0) as u32,
        );
        let px = js_sys::Uint8ClampedArray::new(&get("data")?).to_vec();
        if px.len() != (w * h * 4) as usize {
            return Err("the browser returned an image of the wrong size".into());
        }
        Ok(Rgba::new(w, h, px))
    }

    pub fn spawn(job: impl std::future::Future<Output = ()> + 'static) {
        wasm_bindgen_futures::spawn_local(job);
    }
}

/// A map's tier by its width, for the loading statistics.
fn tier_of(w: u32) -> &'static str {
    match w {
        0..=1024 => "1k",
        1025..=2048 => "2k",
        _ => "4k",
    }
}

/// Files that live in memory rather than under the library folder (objects a person imported,
/// read from a bundle), by path.
pub type MemoryFiles = Arc<Mutex<HashMap<String, Arc<[u8]>>>>;

/// The longest side a plan image keeps on the GPU, pixels.
const MAX_PLAN_SIDE: u32 = 4096;

const PHOTO_PREFIX: &str = "wallphoto:";

/// The store path of a wall photo straightened: the picture's own file plus what makes the
/// straightened picture (its size, the facade's corners, the output size). It is no file: `load`
/// decodes `file` (held in memory) and warps it, so the store, its cache and its upload path
/// treat the result like any image.
pub fn photo_path(
    file: &str,
    file_len: usize,
    size_px: [u32; 2],
    corners_px: [[f32; 2]; 4],
    out: [u32; 2],
) -> String {
    let corners: Vec<String> = corners_px.iter().flatten().map(f32::to_string).collect();
    format!(
        "{PHOTO_PREFIX}{}x{}:{}x{}:{file_len}:{}:{file}",
        out[0],
        out[1],
        size_px[0],
        size_px[1],
        corners.join(",")
    )
}

struct PhotoSpec<'a> {
    out: [u32; 2],
    size_px: [u32; 2],
    corners_px: [[f32; 2]; 4],
    file: &'a str,
}

fn parse_photo_path(path: &str) -> Option<PhotoSpec<'_>> {
    let mut parts = path.strip_prefix(PHOTO_PREFIX)?.splitn(5, ':');
    let pair = |s: &str| -> Option<[u32; 2]> {
        let (a, b) = s.split_once('x')?;
        Some([a.parse().ok()?, b.parse().ok()?])
    };
    let out = pair(parts.next()?)?;
    let size_px = pair(parts.next()?)?;
    let _len = parts.next()?;
    let nums: Vec<f32> = parts
        .next()?
        .split(',')
        .map(|n| n.parse().ok())
        .collect::<Option<_>>()?;
    let [a, b, c, d, e, f, g, h] = nums[..] else {
        return None;
    };
    Some(PhotoSpec {
        out,
        size_px,
        corners_px: [[a, b], [c, d], [e, f], [g, h]],
        file: parts.next()?,
    })
}

/// Decodes the photo of `spec` (held in memory) and straightens it.
async fn load_photo(spec: PhotoSpec<'_>, memory: &MemoryFiles) -> Result<Rgba, String> {
    let bytes = memory
        .lock()
        .ok()
        .and_then(|m| m.get(spec.file).cloned())
        .ok_or_else(|| format!("the photo `{}` is not loaded", spec.file))?;
    let t = now_ms();
    let img = io::decode(bytes.to_vec()).await?;
    // The decoder's size is the truth; the corners were given for the size the header said.
    let k = [
        img.w as f32 / spec.size_px[0].max(1) as f32,
        img.h as f32 / spec.size_px[1].max(1) as f32,
    ];
    let corners = spec.corners_px.map(|c| [c[0] * k[0], c[1] * k[1]]);
    let px = visioncraft_core::wall_photo::rectify(&img.px, [img.w, img.h], corners, spec.out)?;
    crate::load_stats::add("wall photo decode and straighten", now_ms() - t);
    Ok(Rgba::new(spec.out[0], spec.out[1], px))
}

/// Averages `img` down by a whole factor until its sides are at most `max` (blocks at the edge
/// are smaller). Its picture stays the same; only the pixels get fewer.
pub fn shrink(img: &mut Rgba, max: u32) {
    let f = img.w.max(img.h).div_ceil(max.max(1));
    if f <= 1 || img.bc.is_some() {
        return;
    }
    let (w, h) = (img.w.div_ceil(f), img.h.div_ceil(f));
    let mut out = vec![0u8; (w * h * 4) as usize];
    for y in 0..h {
        for x in 0..w {
            let mut sum = [0u32; 4];
            let mut n = 0;
            for yy in y * f..((y + 1) * f).min(img.h) {
                for xx in x * f..((x + 1) * f).min(img.w) {
                    let at = ((yy * img.w + xx) * 4) as usize;
                    for c in 0..4 {
                        sum[c] += u32::from(img.px[at + c]);
                    }
                    n += 1;
                }
            }
            let at = ((y * w + x) * 4) as usize;
            for c in 0..4 {
                out[at + c] = (sum[c] / n.max(1)) as u8;
            }
        }
    }
    (img.w, img.h, img.px) = (w, h, out);
}

/// Compresses on the work pool (natively), so that library maps, model pictures and plants
/// share its cores and the frame's thread keeps one: several at once, finer tiers after the
/// 1k maps. The pixels come back with the result (kept when it cannot compress).
#[cfg(not(target_arch = "wasm32"))]
fn compress_one(
    px: Vec<u8>,
    w: u32,
    h: u32,
    kind: BcKind,
    space: ColorSpace,
) -> (Vec<u8>, Option<Compressed>) {
    let t = now_ms();
    let tier = tier_of(w);
    let urgency = match tier {
        "1k" => 0.0,
        "2k" => 20.0,
        _ => 40.0,
    };
    let got = crate::work_pool::run_wait(urgency, move || {
        let c = crate::load_stats::time(&format!("BC compression (library) {tier}"), || {
            visioncraft_render::bc::compress(&px, w, h, kind, space)
        });
        (px, c)
    });
    crate::load_stats::add(
        "~BC compression (library) wall, waiting included",
        now_ms() - t,
    );
    got.unwrap_or_default()
}

/// Natively on the work pool; on the web in the texture worker, so the page does not freeze
/// for the seconds a 4k map takes in wasm. The pixels come back.
async fn compress_any(
    px: Vec<u8>,
    w: u32,
    h: u32,
    kind: BcKind,
    space: ColorSpace,
) -> (Vec<u8>, Option<Arc<Compressed>>) {
    #[cfg(not(target_arch = "wasm32"))]
    {
        let (px, c) = compress_one(px, w, h, kind, space);
        (px, c.map(Arc::new))
    }
    #[cfg(target_arch = "wasm32")]
    {
        let t = now_ms();
        let c = crate::texture_worker::compress(&px, w, h, kind, space).await;
        crate::load_stats::add(
            &format!("BC compression (texture worker, wall) {}", tier_of(w)),
            now_ms() - t,
        );
        (px, c)
    }
}

/// A library map (`kind` "map") or a model picture ("picture") compressed on an earlier visit,
/// out of the browser's cache.
#[cfg(target_arch = "wasm32")]
async fn web_compressed(kind: &str, key: u64) -> Option<Arc<Compressed>> {
    let b = crate::web_cache::get(kind, key).await?;
    let (_, mut images) = crate::plant_cache::decode_textures(&b)?;
    (images.len() == 1).then(|| images.remove(0).0)
}

#[cfg(target_arch = "wasm32")]
fn store_web_compressed(kind: &str, key: u64, c: &Arc<Compressed>) {
    let bytes = crate::plant_cache::encode_textures(&([0.0; 3], vec![(c.clone(), false)]));
    crate::web_cache::put(kind, key, &bytes);
}

/// `compress`: block-compress library material maps and model pictures (on a device with BC
/// formats; off the frame's thread: a loader thread natively, the texture worker on the web).
async fn load(
    key: &Key,
    base: &io::Base,
    memory: &MemoryFiles,
    compress: bool,
) -> Result<Loaded, String> {
    if let Key::Image { path, .. } = key
        && let Some(spec) = parse_photo_path(path)
    {
        return load_photo(spec, memory).await.map(Loaded::Image);
    }
    let held = memory.lock().ok().and_then(|m| m.get(key.path()).cloned());
    let bytes = match held {
        Some(b) => b.to_vec(),
        None => io::read(base, key.path()).await?,
    };
    Ok(match key {
        Key::Bytes(_) => Loaded::Bytes(bytes),
        Key::Image { path, srgb, .. } => {
            // A map compressed before comes off the disk (`plant_cache`), in the browser out of
            // its cache (`web_cache`).
            let cache_key = crate::plant_cache::key(&[
                b"library map",
                path.as_bytes(),
                &[u8::from(*srgb)],
                &crate::plant_cache::digest(&bytes),
            ]);
            #[cfg(not(target_arch = "wasm32"))]
            if compress
                && bc_kind_of(path).is_some()
                && let Some(c) = crate::load_stats::time("disk cache read (library map)", || {
                    crate::plant_cache::compressed(cache_key)
                })
            {
                let mut img = Rgba::new(c.width, c.height, Vec::new());
                img.bc = Some(c);
                return Ok(Loaded::Image(img));
            }
            #[cfg(target_arch = "wasm32")]
            if compress
                && bc_kind_of(path).is_some()
                && let Some(c) = web_compressed("map", cache_key).await
            {
                let mut img = Rgba::new(c.width, c.height, Vec::new());
                img.bc = Some(c);
                return Ok(Loaded::Image(img));
            }
            let t = now_ms();
            let mut img = io::decode(bytes).await?;
            crate::load_stats::add(
                &format!("material map decode {}", tier_of(img.w)),
                now_ms() - t,
            );
            // A plan image (anything that is not a library map) may be larger than a GPU takes:
            // averaged down to at most `MAX_PLAN_SIDE`.
            if bc_kind_of(path).is_none() && !path.starts_with("materials/") {
                shrink(&mut img, MAX_PLAN_SIDE);
            }
            if compress && let Some(kind) = bc_kind_of(path) {
                let space = if *srgb {
                    ColorSpace::Srgb
                } else {
                    ColorSpace::Linear
                };
                let px = std::mem::take(&mut img.px);
                let (px, c) = compress_any(px, img.w, img.h, kind, space).await;
                img.px = px;
                if let Some(c) = c {
                    #[cfg(not(target_arch = "wasm32"))]
                    crate::plant_cache::store_compressed(cache_key, &c);
                    #[cfg(target_arch = "wasm32")]
                    store_web_compressed("map", cache_key, &c);
                    img.bc = Some(c);
                    img.px = Vec::new();
                }
            }
            Loaded::Image(img)
        }
        Key::Thumb(_) => Loaded::Image(io::decode(bytes).await?),
        Key::Glb(_) => {
            let glb = crate::load_stats::time("GLB parse", || gltf_load::parse(&bytes))?;
            let mut images = Vec::new();
            // Each picture compresses as what its material uses it for: colour BC1 (BC3 with
            // alpha), normal map BC5, occlusion-roughness-metallic BC1, a glTF occlusion texture
            // of its own BC4 (its red channel). One used two ways stays.
            let mut role: HashMap<usize, Option<(BcKind, ColorSpace)>> = HashMap::new();
            for m in &glb.materials {
                let uses = [
                    m.base_image.map(|i| (i, BcKind::Rgb, ColorSpace::Srgb)),
                    m.normal_image
                        .map(|i| (i, BcKind::Normal, ColorSpace::Linear)),
                    m.orm_image.map(|i| (i, BcKind::Rgb, ColorSpace::Linear)),
                    m.occlusion_image
                        .map(|i| (i, BcKind::Gray, ColorSpace::Linear)),
                ];
                for (i, kind, space) in uses.into_iter().flatten() {
                    let e = role.entry(i).or_insert(Some((kind, space)));
                    if *e != Some((kind, space)) {
                        *e = None;
                    }
                }
            }
            let glb_digest = crate::plant_cache::digest(&bytes);
            for (i, encoded) in glb.images.iter().enumerate() {
                let use_as = role.get(&i).copied().flatten().filter(|_| compress);
                // A picture compressed before comes off the disk (`plant_cache`), in the browser
                // out of its cache (`web_cache`).
                let cache_key = use_as.map(|(kind, space)| {
                    crate::plant_cache::key(&[
                        b"model picture",
                        &glb_digest,
                        &(i as u32).to_le_bytes(),
                        crate::texture_worker::kind_name(kind).as_bytes(),
                        &[u8::from(space == ColorSpace::Srgb)],
                    ])
                });
                #[cfg(not(target_arch = "wasm32"))]
                if let Some(c) = cache_key.and_then(crate::plant_cache::compressed) {
                    let mut img = Rgba::new(c.width, c.height, Vec::new());
                    img.bc = Some(c);
                    images.push(img);
                    continue;
                }
                #[cfg(target_arch = "wasm32")]
                if let Some(k) = cache_key
                    && let Some(c) = web_compressed("picture", k).await
                {
                    let mut img = Rgba::new(c.width, c.height, Vec::new());
                    img.bc = Some(c);
                    images.push(img);
                    continue;
                }
                let t = now_ms();
                let mut img = io::decode(encoded.clone()).await?;
                crate::load_stats::add("GLB image decode", now_ms() - t);
                if let Some((mut kind, space)) = use_as {
                    if kind == BcKind::Rgb
                        && space == ColorSpace::Srgb
                        && !img.px.as_chunks::<4>().0.iter().all(|p| p[3] == 255)
                    {
                        kind = BcKind::Rgba;
                    }
                    let px = std::mem::take(&mut img.px);
                    let (px, c) = compress_any(px, img.w, img.h, kind, space).await;
                    img.px = px;
                    if let Some(c) = c {
                        #[cfg(not(target_arch = "wasm32"))]
                        if let Some(k) = cache_key {
                            crate::plant_cache::store_compressed(k, &c);
                        }
                        #[cfg(target_arch = "wasm32")]
                        if let Some(k) = cache_key {
                            store_web_compressed("picture", k, &c);
                        }
                        img.bc = Some(c);
                        img.px = Vec::new();
                    }
                }
                images.push(img);
            }
            Loaded::Glb(GlbData { glb, images })
        }
        Key::Hdr(_) => {
            let img = image::load_from_memory_with_format(&bytes, image::ImageFormat::Hdr)
                .map_err(|e| e.to_string())?
                .into_rgb32f();
            Loaded::Hdr(HdrData {
                w: img.width(),
                h: img.height(),
                rgb: img.into_raw(),
            })
        }
    })
}

// ---- the store ----

type Inbox = Arc<Mutex<Vec<(Key, Result<Loaded, String>)>>>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    Absent,
    Pending,
    Ready,
    Failed,
}

/// Counters for the measurements and the debug overlay.
#[derive(Clone, Debug, Default)]
pub struct StoreStats {
    pub uploads: u32,
    pub worst_upload_ms: f64,
    /// What the worst upload was: size and whether compressed.
    pub worst_upload: String,
    pub total_upload_ms: f64,
    pub evictions: u32,
    pub peak_texture_bytes: u64,
}

pub struct AssetStore {
    base: io::Base,
    queue: Queue,
    inflight: HashSet<Key>,
    failed: HashSet<Key>,
    inbox: Inbox,
    pending_tex: Vec<(Key, f32, Rgba)>,
    /// Imported files, read before the library folder.
    pub memory: MemoryFiles,
    done: HashMap<Key, Loaded>,
    textures: HashMap<Key, TextureId>,
    lru: Lru,
    tick: u64,
    evicted: Vec<Key>,
    /// Bumps whenever the set of resident textures changes.
    pub rev: u64,
    /// New problems in plain words, for the toasts.
    pub messages: Vec<String>,
    /// No notice when the asset library (its catalogue) is missing.
    pub quiet_missing: bool,
    /// GPU texture memory above which the least recently used things go.
    pub cap_bytes: u64,
    pub max_inflight: usize,
    pub stats: StoreStats,
    /// The GPU holds more texture memory than `cap_bytes` (as of the last frame).
    pub over_cap: bool,
    /// Paths `cancel` dropped, taken out of the queue at the next pump.
    cancelled: std::cell::RefCell<Vec<String>>,
    /// The compressed picture going up over frames: (key, job, its GPU bytes).
    streaming: Option<(Key, UploadJob, u64)>,
    /// Compress library material maps (the device has BC formats).
    pub compress: bool,
    /// The renderer's texture memory as of the last frame.
    pub texture_bytes: u64,
    /// Bytes of a compressed picture written per frame (`STREAM_BYTES_PER_FRAME`; a picture
    /// being taken, with no frame to keep smooth, writes whole maps).
    pub stream_bytes: usize,
}

/// Bytes of a compressed picture written per frame (a 4k BC1 map with mips is about 11 MB, 44
/// frames): small writes keep each step to a few milliseconds.
const STREAM_BYTES_PER_FRAME: usize = 256 << 10;

/// Entries used within this many ticks (frames) are never evicted.
const PROTECT_TICKS: u64 = 90;

impl Default for AssetStore {
    fn default() -> Self {
        Self::new()
    }
}

/// The notice when the catalogue is missing: the folder and why; on one line the folders that
/// were candidates when there were several (one is named by the first words already); the
/// hints.
fn missing_library_message(base: &str, why: &str, looked_in: &[String]) -> String {
    let looked = if looked_in.len() > 1 {
        format!(" Looked in: {}.", looked_in.join(", "))
    } else {
        String::new()
    };
    format!(
        "No asset library found at {base} ({why}).{looked} Objects and library materials are unavailable; start with --assets <dir>, set VISIONCRAFT_ASSETS, or open the page with ?assets=<url>."
    )
}

impl AssetStore {
    pub fn new() -> Self {
        Self {
            base: io::base(),
            queue: Queue::default(),
            inflight: HashSet::new(),
            failed: HashSet::new(),
            inbox: Inbox::default(),
            memory: MemoryFiles::default(),
            pending_tex: Vec::new(),
            done: HashMap::new(),
            textures: HashMap::new(),
            lru: Lru::default(),
            tick: 0,
            evicted: Vec::new(),
            rev: 0,
            messages: Vec::new(),
            quiet_missing: false,
            cap_bytes: if cfg!(target_arch = "wasm32") {
                700 << 20
            } else {
                1536 << 20
            },
            // Natively loads decode on their own threads and compress on the pool: enough at
            // once to keep the pool busy.
            max_inflight: if cfg!(target_arch = "wasm32") {
                6
            } else {
                crate::work_pool::size().clamp(4, 16)
            },
            stats: StoreStats::default(),
            over_cap: false,
            compress: false,
            streaming: None,
            cancelled: Default::default(),
            texture_bytes: 0,
            stream_bytes: STREAM_BYTES_PER_FRAME,
        }
    }

    pub fn base_description(&self) -> String {
        io::describe(&self.base)
    }

    pub fn tick(&self) -> u64 {
        self.tick
    }

    /// Holds `bytes` as the file at `path` (an imported object): it loads from memory from now
    /// on, and a failed earlier attempt (the file was missing) is forgotten.
    pub fn provide(&mut self, path: &str, bytes: Arc<[u8]>) {
        if let Ok(mut m) = self.memory.lock() {
            m.insert(path.to_string(), bytes);
        }
        self.failed.retain(|k| k.path() != path);
    }

    /// The bytes of a file held in memory.
    pub fn provided(&self, path: &str) -> Option<Arc<[u8]>> {
        self.memory.lock().ok()?.get(path).cloned()
    }

    /// The bytes of a library file on disk beneath the library folder (the native window reads
    /// them for `query.clips`; a file that is not there is `None`).
    #[cfg(not(target_arch = "wasm32"))]
    pub fn library_file(&self, file: &str) -> Option<Vec<u8>> {
        safe_path(file).ok()?;
        std::fs::read(self.base.dir.join(file)).ok()
    }

    /// Drops a file asked for and not yet being fetched (a fetch under way finishes).
    pub fn cancel(&self, path: &str) {
        self.cancelled.borrow_mut().push(path.to_string());
    }

    /// Asks for a file; nothing happens when it is loaded, loading or has failed.
    pub fn want(&mut self, key: Key, priority: f32) {
        let have = self.done.contains_key(&key)
            || self.textures.contains_key(&key)
            || self.inflight.contains(&key)
            || self.failed.contains(&key)
            || self.lru.contains(&key);
        if !have {
            self.queue.push(key, priority);
        }
    }

    pub fn state(&self, key: &Key) -> State {
        if self.done.contains_key(key) || self.textures.contains_key(key) {
            State::Ready
        } else if self.failed.contains(key) {
            State::Failed
        } else if self.inflight.contains(key) || self.queue.contains(key) {
            State::Pending
        } else {
            State::Absent
        }
    }

    /// The renderer texture of a library image when it is resident (marking it used); else asks.
    pub fn texture(
        &mut self,
        path: &str,
        srgb: bool,
        repeat: bool,
        priority: f32,
    ) -> Option<TextureId> {
        let key = Key::Image {
            path: path.to_string(),
            srgb,
            repeat,
        };
        if let Some(id) = self.textures.get(&key) {
            self.lru.touch(&key, self.tick);
            return Some(*id);
        }
        self.want(key, priority);
        None
    }

    /// Takes a loaded file that is not a renderer texture (an index, a GLB, an HDR, a thumbnail).
    pub fn take(&mut self, key: &Key) -> Option<Loaded> {
        self.done.remove(key)
    }

    /// Whether a taken GLB or other owner-held resource is still counted (see `track`).
    pub fn track(&mut self, key: Key, bytes: u64) {
        self.lru.insert(key, bytes, self.tick);
    }

    pub fn touch(&mut self, key: &Key) {
        self.lru.touch(key, self.tick);
    }

    pub fn untrack(&mut self, key: &Key) {
        self.lru.remove(key);
    }

    /// Evicts `key` as memory pressure would (for tests of what outlives an eviction).
    #[cfg(test)]
    pub fn evict(&mut self, key: Key) {
        self.lru.remove(&key);
        self.stats.evictions += 1;
        self.evicted.push(key);
    }

    /// Things the owner must release (GLB models evicted for memory).
    pub fn take_evicted(&mut self) -> Vec<Key> {
        std::mem::take(&mut self.evicted)
    }

    pub fn busy(&self) -> bool {
        !self.queue.is_empty()
            || !self.inflight.is_empty()
            || !self.pending_tex.is_empty()
            || self.streaming.is_some()
    }

    /// Up to `n` files on their way (being read and decoded, or going up), for a message.
    pub fn loading_names(&self, n: usize) -> Vec<String> {
        let mut out: Vec<String> = self.inflight.iter().map(|k| k.path().to_string()).collect();
        out.extend(self.pending_tex.iter().map(|p| p.0.path().to_string()));
        out.extend(self.streaming.iter().map(|s| s.0.path().to_string()));
        out.sort();
        out.dedup();
        out.truncate(n);
        out
    }

    pub fn queued(&self) -> usize {
        self.queue.len() + self.inflight.len() + self.pending_tex.len()
    }

    /// Uploads decoded pixels as a renderer texture; times the call into the statistics.
    pub fn upload(
        &mut self,
        r: &mut Renderer,
        img: &Rgba,
        srgb: bool,
        repeat: bool,
    ) -> Option<TextureId> {
        let t = now_ms();
        let id = match &img.bc {
            Some(c) => r.add_compressed(c.clone(), repeat).ok(),
            None => r
                .add_texture(&TextureDesc {
                    width: img.w,
                    height: img.h,
                    rgba8: &img.px,
                    color_space: if srgb {
                        ColorSpace::Srgb
                    } else {
                        ColorSpace::Linear
                    },
                    repeat,
                })
                .ok(),
        };
        let ms = now_ms() - t;
        crate::load_stats::add(&format!("texture upload {}", tier_of(img.w)), ms);
        self.stats.uploads += 1;
        self.stats.total_upload_ms += ms;
        if ms > self.stats.worst_upload_ms {
            self.stats.worst_upload = format!(
                "{}x{} {}",
                img.w,
                img.h,
                if img.bc.is_some() { "BC" } else { "RGBA8" }
            );
        }
        self.stats.worst_upload_ms = self.stats.worst_upload_ms.max(ms);
        id
    }

    /// Marks a key as failed for good and raises one message (none for thumbnails; the other
    /// indexes stay quiet when the catalogue itself is missing; at most four detailed ones).
    pub fn fail_key(&mut self, key: Key, why: &str) {
        let catalog_failed = self.failed.iter().any(|k| k.path() == "catalog.json");
        if key.path() == "catalog.json" {
            if !self.quiet_missing {
                self.messages.push(missing_library_message(
                    &self.base_description(),
                    why,
                    &io::looked_in(&self.base),
                ));
            }
        } else if matches!(key, Key::Thumb(_))
            || (matches!(key, Key::Bytes(_)) && catalog_failed)
            || is_tier_file(key.path())
        {
            // A missing higher tier (or tiers.json) quietly falls back to the base files.
        } else if self.failed.len() < 4 {
            self.messages
                .push(format!("Could not load {}: {why}", key.path()));
        } else if self.failed.len() == 4 {
            self.messages
                .push("More library files could not be loaded".into());
        }
        self.failed.insert(key);
    }

    /// One frame of work: start loads (most urgent first), collect finished ones, evict above the
    /// cap, upload decoded textures within `budget`. Returns true when the resident textures
    /// changed (anything holding texture ids must look again).
    pub fn pump(&mut self, r: &mut Renderer, budget: &Budget) -> bool {
        self.tick += 1;
        for p in self.cancelled.get_mut().drain(..) {
            self.queue.remove_path(&p);
        }
        while self.inflight.len() < self.max_inflight {
            let Some((key, _)) = self.queue.pop() else {
                break;
            };
            self.inflight.insert(key.clone());
            let (inbox, base, memory) =
                (self.inbox.clone(), self.base.clone(), self.memory.clone());
            let compress = self.compress;
            io::spawn(async move {
                let result = load(&key, &base, &memory, compress).await;
                inbox.lock().expect("asset inbox").push((key, result));
            });
        }
        let arrived = std::mem::take(&mut *self.inbox.lock().expect("asset inbox"));
        for (key, result) in arrived {
            self.inflight.remove(&key);
            match result {
                Err(e) => self.fail_key(key, &e),
                Ok(Loaded::Image(img)) if matches!(key, Key::Image { .. }) => {
                    self.pending_tex.push((key, 0.0, img));
                }
                Ok(loaded) => {
                    self.done.insert(key, loaded);
                }
            }
        }
        let mut changed = false;
        let texture_bytes = content_texture_bytes(r);
        self.texture_bytes = texture_bytes;
        self.stats.peak_texture_bytes = self.stats.peak_texture_bytes.max(texture_bytes);
        let over = texture_bytes.saturating_sub(self.cap_bytes);
        self.over_cap = over > 0;
        if over > 0 {
            // Higher tiers go first, even in view: the base files under them stay, so the
            // picture only gets coarser, never blank.
            let mut victims = self.lru.victims_where(over, is_tier_file);
            let freed: u64 = victims.iter().filter_map(|k| self.lru.bytes(k)).sum();
            if freed < over {
                let more: Vec<Key> = self
                    .lru
                    .victims(over - freed, self.tick.saturating_sub(PROTECT_TICKS))
                    .into_iter()
                    .filter(|k| !victims.contains(k))
                    .collect();
                victims.extend(more);
            }
            for key in victims {
                self.lru.remove(&key);
                self.stats.evictions += 1;
                if let Some(id) = self.textures.remove(&key) {
                    r.remove_texture(id);
                    changed = true;
                } else {
                    self.evicted.push(key);
                }
            }
        }
        // Nothing new goes up while over the cap and nothing could be freed: no thrashing.
        let room = over == 0 || changed || !self.evicted.is_empty();
        // A compressed picture goes up a few megabytes per frame (a 4k map in one write cost
        // the frame up to 100 ms); only once complete does anything use it. Several steps (and
        // pictures) a frame while the frame's budget lasts: a 1k map is a few steps.
        for _ in 0..64 {
            self.stream_step(r, budget, room, &mut changed);
            if self.streaming.is_none() || !room || budget.spent() {
                break;
            }
        }
        if changed {
            self.rev += 1;
        }
        changed
    }

    /// One step of the picture going up, then the next decoded pictures (plain ones go up at
    /// once, a compressed one starts streaming).
    fn stream_step(&mut self, r: &mut Renderer, budget: &Budget, room: bool, changed: &mut bool) {
        if let Some((key, job, cost)) = &mut self.streaming {
            let t = now_ms();
            let done = r.upload_step(job, self.stream_bytes);
            let ms = now_ms() - t;
            crate::load_stats::add("texture upload step (BC, streamed)", ms);
            self.stats.worst_upload_ms = self.stats.worst_upload_ms.max(ms);
            match done {
                None => {}
                Some(result) => {
                    let (key, cost) = (key.clone(), *cost);
                    self.streaming = None;
                    self.stats.uploads += 1;
                    match result {
                        Ok(id) => {
                            self.lru.insert(key.clone(), cost, self.tick);
                            self.texture_bytes += cost;
                            self.textures.insert(key, id);
                            *changed = true;
                        }
                        Err(e) => self.fail_key(key, &e),
                    }
                }
            }
        }
        while room && self.streaming.is_none() && !self.pending_tex.is_empty() {
            let (key, _, img) = self.pending_tex.swap_remove(0);
            let Key::Image { srgb, repeat, .. } = key else {
                continue;
            };
            // A higher tier that no longer fits (the base files filled the budget meanwhile)
            // is dropped, not uploaded: the base stays, it may be asked for again later.
            if is_tier_file(key.path()) && !self.fits(img.gpu_bytes()) {
                continue;
            }
            if let Some(c) = &img.bc {
                self.streaming = Some((key, UploadJob::new(c.clone(), repeat), img.gpu_bytes()));
                break;
            }
            match self.upload(r, &img, srgb, repeat) {
                Some(id) => {
                    let cost = img.gpu_bytes();
                    self.lru.insert(key.clone(), cost, self.tick);
                    self.texture_bytes += cost;
                    self.textures.insert(key, id);
                    *changed = true;
                }
                None => self.fail_key(key, "the GPU refused the texture"),
            }
            if budget.spent() {
                break;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_wall_photo_path_carries_its_parameters_and_a_file_with_colons() {
        let corners = [[10.0, 90.5], [100.0, 80.0], [95.25, 10.0], [12.0, 5.0]];
        let path = super::photo_path("photos/a:b.jpg", 1234, [120, 100], corners, [512, 256]);
        let spec = super::parse_photo_path(&path).unwrap();
        assert_eq!(spec.out, [512, 256]);
        assert_eq!(spec.size_px, [120, 100]);
        assert_eq!(spec.corners_px, corners);
        assert_eq!(spec.file, "photos/a:b.jpg");
        assert!(super::parse_photo_path("materials/brick/basecolor.jpg").is_none());
        assert!(super::parse_photo_path("wallphoto:garbage").is_none());
    }

    /// A 4 x 2 JPEG (its left half red, its right half blue) with an EXIF orientation of
    /// `value` spliced in behind its SOI, and the EXIF bytes (a TIFF header) the APP1 holds:
    /// big-endian when `be`, little-endian otherwise.
    #[cfg(not(target_arch = "wasm32"))]
    fn jpeg_with_orientation(value: u16, be: bool) -> (Vec<u8>, Vec<u8>) {
        use image::ImageEncoder;
        let mut px = Vec::new();
        for _ in 0..2 {
            for x in 0..4 {
                px.extend(if x < 2 { [220, 30, 30] } else { [30, 30, 220] });
            }
        }
        let mut encoded = Vec::new();
        image::codecs::jpeg::JpegEncoder::new(&mut encoded)
            .write_image(&px, 4, 2, image::ExtendedColorType::Rgb8)
            .unwrap();
        assert!(encoded.starts_with(&[0xFF, 0xD8]));
        // a TIFF header, IFD0 at 8 with the orientation tag (0x0112, a SHORT that comes once),
        // and no next IFD
        let mut tiff = if be {
            b"MM\0\x2a\0\0\0\x08\0\x01\x01\x12\0\x03\0\0\0\x01".to_vec()
        } else {
            b"II\x2a\0\x08\0\0\0\x01\0\x12\x01\x03\0\x01\0\0\0".to_vec()
        };
        tiff.extend(if be {
            value.to_be_bytes()
        } else {
            value.to_le_bytes()
        });
        tiff.extend([0; 6]);
        let mut bytes = encoded[..2].to_vec();
        bytes.extend([0xFF, 0xE1]);
        bytes.extend(u16::try_from(tiff.len() + 8).unwrap().to_be_bytes());
        bytes.extend(b"Exif\0\0");
        bytes.extend(&tiff);
        bytes.extend(&encoded[2..]);
        (bytes, tiff)
    }

    /// A JPEG's pixels come as the picture is displayed: the core reads the EXIF orientation
    /// (as the `image` crate's own reader does), `decode` turns the pixels by it, and the size
    /// is the one the core's `image_size` reports.
    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn decode_turns_a_jpeg_as_its_exif_orientation_says() {
        use visioncraft_core::underlay;
        for be in [true, false] {
            for value in 1..=8u16 {
                let (bytes, tiff) = jpeg_with_orientation(value, be);
                let expected = if (5..=8).contains(&value) {
                    [2, 4]
                } else {
                    [4, 2]
                };
                assert_eq!(
                    underlay::jpeg_orientation(&bytes),
                    value as u8,
                    "orientation {value}"
                );
                assert_eq!(
                    underlay::image_size(&bytes),
                    Ok(expected),
                    "orientation {value}"
                );
                assert_eq!(
                    image::metadata::Orientation::from_exif(value as u8),
                    image::metadata::Orientation::from_exif_chunk(&tiff),
                    "orientation {value}"
                );
                let img = pollster::block_on(super::io::decode(bytes)).unwrap();
                assert_eq!([img.w, img.h], expected, "orientation {value}");
                // 6 turns 90 degrees clockwise (the red left half comes on top), 8 the other way
                if value == 6 || value == 8 {
                    for y in 0..4u32 {
                        for x in 0..2u32 {
                            let p = &img.px[(y * 2 + x) as usize * 4..][..3];
                            let red = (y < 2) == (value == 6);
                            if red {
                                assert!(p[0] > 150 && p[2] < 100, "({x}, {y}): {p:?}");
                            } else {
                                assert!(p[2] > 150 && p[0] < 100, "({x}, {y}): {p:?}");
                            }
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn a_large_plan_image_is_averaged_down_to_fit() {
        // 5 x 3 pixels, left two columns black, the rest white; at most 2 on a side: factor 3
        let mut px = Vec::new();
        for _ in 0..3 {
            for x in 0..5 {
                px.extend(if x < 2 {
                    [0, 0, 0, 255]
                } else {
                    [255, 255, 255, 255]
                });
            }
        }
        let mut img = super::Rgba::new(5, 3, px);
        super::shrink(&mut img, 2);
        assert_eq!((img.w, img.h), (2, 1));
        // the first block holds two black and one white column, the second two white columns
        assert_eq!(img.px[..4], [85, 85, 85, 255]);
        assert_eq!(img.px[4..], [255, 255, 255, 255]);
        let mut small = super::Rgba::new(1, 1, vec![9, 9, 9, 255]);
        super::shrink(&mut small, 4096);
        assert_eq!((small.w, small.px.len()), (1, 4));
    }

    use super::*;

    fn k(p: &str) -> Key {
        Key::Glb(p.into())
    }

    #[test]
    fn tier_files_are_told_apart_from_base_files() {
        for p in [
            "tiers.json",
            "materials/bricks028/2k/basecolor.jpg",
            "materials/bricks028/4k/orm.jpg",
            "skies/noon/sky_4k.hdr",
            "models/bench/lod0_2k.glb",
        ] {
            assert!(super::is_tier_file(p), "{p}");
        }
        for p in [
            "materials/bricks028/basecolor.jpg",
            "skies/noon/sky_1k.hdr",
            "catalog.json",
        ] {
            assert!(!super::is_tier_file(p), "{p}");
        }
    }

    #[test]
    fn queue_serves_the_nearest_first_and_keeps_the_smaller_priority() {
        let mut q = Queue::default();
        q.push(k("far"), 90.0);
        q.push(k("near"), 3.0);
        q.push(k("mid"), 20.0);
        q.push(k("far"), 1.0); // asked again, now urgent
        q.push(k("mid"), 50.0); // asked again, less urgent: ignored
        assert_eq!(q.len(), 3);
        let order: Vec<String> = std::iter::from_fn(|| q.pop())
            .map(|(k, _)| k.path().to_string())
            .collect();
        assert_eq!(order, ["far", "near", "mid"]);
    }

    #[test]
    fn queue_keeps_arrival_order_among_equals() {
        let mut q = Queue::default();
        for p in ["a", "b", "c"] {
            q.push(k(p), 1.0);
        }
        assert_eq!(q.pop().unwrap().0.path(), "a");
        assert_eq!(q.pop().unwrap().0.path(), "b");
    }

    #[test]
    fn coarse_levels_beat_finer_ones_at_the_same_distance() {
        assert!(priority(10.0, 2, 2) < priority(10.0, 0, 2));
        assert!(priority(2.0, 0, 2) < priority(60.0, 0, 2));
    }

    #[test]
    fn lru_evicts_oldest_first_and_spares_the_recent() {
        let mut l = Lru::default();
        l.insert(k("a"), 100, 1);
        l.insert(k("b"), 100, 2);
        l.insert(k("c"), 100, 50);
        l.touch(&k("a"), 3);
        assert_eq!(l.total, 300);
        // free 150 bytes, protecting everything used at tick 50 or later
        assert_eq!(l.victims(150, 50), vec![k("b"), k("a")]);
        // 100 is enough with one
        assert_eq!(l.victims(100, 50), vec![k("b")]);
        // nothing is evictable when everything is recent
        assert!(l.victims(100, 0).is_empty());
        l.remove(&k("b"));
        assert_eq!(l.total, 200);
        l.insert(k("a"), 10, 4); // re-inserting replaces the size
        assert_eq!(l.total, 110);
    }

    #[test]
    fn library_paths_cannot_escape() {
        assert!(safe_path("models/a/lod0.glb").is_ok());
        for bad in ["../x", "/etc/passwd", "a/../../b", "C:/x", "a\\b"] {
            assert!(safe_path(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn texture_cost_counts_the_mip_chain() {
        assert_eq!(texture_cost(1024, 1024), 1024 * 1024 * 4 * 4 / 3);
    }

    // ---- where the library is looked for: `io::pick` decides from what the command line and
    // the environment hold, without reading either, so the order is tested here ----

    #[cfg(not(target_arch = "wasm32"))]
    use std::path::{Path, PathBuf};

    /// Every source set: a launch from an AppImage (its runtime's mount holds the executable).
    #[cfg(not(target_arch = "wasm32"))]
    fn sources() -> io::Sources {
        io::Sources {
            args: vec!["visioncraft".into()],
            assets_env: None,
            appimage: Some("/opt/visioncraft-v0.2.0-x86_64.AppImage".into()),
            xdg_data_home: Some("/home/garden/.local/data".into()),
            home: Some("/home/garden".into()),
            exe: Some("/tmp/.mount_vgAGBN/usr/bin/visioncraft".into()),
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn p(path: &str) -> PathBuf {
        PathBuf::from(path)
    }

    /// The order when nothing is given: `./assets`, beside the AppImage file, beside the
    /// executable, in the per-user data folder.
    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn the_library_is_looked_for_beside_the_appimage_and_in_the_data_folder() {
        assert_eq!(
            io::searched(&sources()),
            [
                p("assets"),
                p("/opt/assets"),
                p("/tmp/.mount_vgAGBN/usr/bin/assets"),
                p("/home/garden/.local/data/visioncraft/assets"),
            ]
        );
    }

    /// Each candidate wins over the later ones; a candidate without a catalogue is skipped.
    /// With no catalogue anywhere the first one stays (the fallback `assets`, so the message
    /// names it), and the candidates are reported either way.
    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn the_first_candidate_with_a_catalogue_wins() {
        let s = sources();
        let c = io::searched(&s);
        assert_eq!(c.len(), 4);
        for i in 0..c.len() {
            // the catalogue is in this candidate and in every later one
            let got = io::pick(&s, |path: &Path| c[i..].iter().any(|q| q == path));
            assert_eq!(got.dir, c[i], "candidate {i}");
            assert_eq!(got.looked_in, c, "candidate {i}");
        }
        let none = io::pick(&s, |_| false);
        assert_eq!(none.dir, p("assets"));
        assert_eq!(none.looked_in, c);
    }

    /// `--assets <dir>`, else `VISIONCRAFT_ASSETS`, is taken as given: without a catalogue too
    /// (so the message names it), over a candidate that has one; nothing else is looked at.
    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn the_given_folder_wins_even_without_a_catalogue() {
        let mut s = sources();
        s.args.extend(["--assets".into(), "/elsewhere/lib".into()]);
        let got = io::pick(&s, |_| true);
        assert_eq!(got.dir, p("/elsewhere/lib"));
        assert_eq!(got.looked_in, [p("/elsewhere/lib")]);
        // the environment is the other way to give it
        s.args.truncate(1);
        s.assets_env = Some("/from/env/lib".into());
        let got = io::pick(&s, |_| true);
        assert_eq!(got.dir, p("/from/env/lib"));
        assert_eq!(got.looked_in, [p("/from/env/lib")]);
        // `--assets` as the last word gives nothing
        s.args.push("--assets".into());
        assert_eq!(io::pick(&s, |_| true).dir, p("/from/env/lib"));
    }

    /// An unset or empty environment value is no candidate: without `APPIMAGE` (a plain
    /// binary) nothing is looked for beside an AppImage; an empty or relative `XDG_DATA_HOME`
    /// falls back to `~/.local/share` (as the XDG specification says), and without a home
    /// folder there is no per-user candidate; an empty `VISIONCRAFT_ASSETS` gives nothing.
    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn unset_and_empty_environment_values_are_no_candidates() {
        let mut s = sources();
        let (appimage, data) = (
            p("/opt/assets"),
            p("/home/garden/.local/data/visioncraft/assets"),
        );
        let share = p("/home/garden/.local/share/visioncraft/assets");
        s.appimage = None;
        assert!(!io::searched(&s).contains(&appimage));
        s.appimage = Some(String::new().into());
        assert!(!io::searched(&s).contains(&appimage));
        for empty_or_relative in [
            None,
            Some(String::new().into()),
            Some("relative/data".into()),
        ] {
            s.xdg_data_home = empty_or_relative;
            let c = io::searched(&s);
            assert!(c.contains(&share), "{c:?}");
            assert!(!c.contains(&data), "{c:?}");
        }
        s.home = None;
        let c = io::searched(&s);
        assert!(!c.contains(&share) && !c.contains(&data), "{c:?}");
        s.assets_env = Some(String::new().into());
        assert_eq!(io::pick(&s, |_| false).dir, p("assets"));
    }

    /// The notice of a missing library lists the candidates on one line when there were
    /// several (one is named by its first words already), and keeps the hints.
    #[test]
    fn the_missing_library_notice_says_where_it_looked() {
        let hints = " Objects and library materials are unavailable; start with --assets <dir>, set VISIONCRAFT_ASSETS, or open the page with ?assets=<url>.";
        let several = [
            "assets",
            "/home/garden/Downloads/assets",
            "/tmp/.mount_vgAGBN/usr/bin/assets",
            "/home/garden/.local/share/visioncraft/assets",
        ]
        .map(String::from);
        assert_eq!(
            missing_library_message("assets", "catalog.json: gone", &several),
            format!(
                "No asset library found at assets (catalog.json: gone). Looked in: assets, /home/garden/Downloads/assets, /tmp/.mount_vgAGBN/usr/bin/assets, /home/garden/.local/share/visioncraft/assets.{hints}"
            )
        );
        let one = ["/given/lib".to_string()];
        for looked_in in [&one[..], &[]] {
            assert_eq!(
                missing_library_message("/given/lib", "catalog.json: gone", looked_in),
                format!("No asset library found at /given/lib (catalog.json: gone).{hints}")
            );
        }
    }
}
