use serde::{Deserialize, Serialize};
use std::collections::HashMap;

/// A single item in the capture library (a screenshot or a screen recording).
#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct MediaItem {
    pub id: String,
    pub kind: String, // "screenshot" | "recording"
    pub file_name: String,
    pub created_at: String, // human readable local time
    pub note: String,
    pub width: u32,
    pub height: u32,
    pub size_bytes: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
    /// Poster frame for a recording, as a file name inside the library directory. Screenshots
    /// are their own thumbnail and leave this empty.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thumb_name: Option<String>,
    /// A freshly taken capture that the user has not chosen to keep yet. Drafts are written
    /// to disk (the editor loads the image from there) but are hidden from the library and
    /// swept away on the next launch if they were never saved.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub draft: bool,
    /// Public R2 link, set once this item has been uploaded via the cloud feature.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cloud_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub uploaded_at: Option<String>,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct MonitorInfo {
    pub id: u32,
    pub name: String,
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
    pub scale_factor: f32,
    pub is_primary: bool,
}

/// An on-screen window the user can pick for a window capture. Bounds are in physical
/// pixels in global desktop coordinates, matching `MonitorInfo`.
#[derive(Serialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct WindowInfo {
    pub id: u32,
    pub title: String,
    pub app_name: String,
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
    /// Stacking order; higher is closer to the front.
    pub z: i32,
}

/// Progress of an in-flight scrolling capture.
#[derive(Serialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct ScrollStatus {
    /// Frames merged into the stitched image so far.
    pub frames: u32,
    /// Height of the stitched image in physical pixels.
    pub height: u32,
    /// Rows contributed by the most recent frame; 0 means nothing new was found.
    pub added: u32,
}

#[derive(Serialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct OptimizeResult {
    pub original_size: u64,
    pub new_size: u64,
    pub width: u32,
    pub height: u32,
    pub format: String,
    pub item: MediaItem,
}

/// What the recorder is doing, for any window that needs to show it.
///
/// The stop bar is a window of its own with no access to the app's React state, and after a
/// pause the wall clock no longer matches the recording, so it asks rather than counting.
#[derive(Serialize, Clone, Debug, Default)]
#[serde(rename_all = "camelCase")]
pub struct RecordingState {
    pub recording: bool,
    pub paused: bool,
    /// Whether frames are being kept at this moment. Trails `paused` by the fraction of a second
    /// ffmpeg takes to act on a pause or resume, and is false until the first frame arrives.
    pub live: bool,
    /// Recorded milliseconds, which excludes every pause.
    pub elapsed_ms: u64,
}

#[derive(Serialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct CaptureDevices {
    pub screens: Vec<DeviceEntry>,
    /// Webcams and other video devices that are not screens.
    pub cameras: Vec<DeviceEntry>,
    pub audio: Vec<DeviceEntry>,
    pub ffmpeg_available: bool,
}

#[derive(Serialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct DeviceEntry {
    pub index: String,
    pub name: String,
}

/// Options passed from the frontend to start a screen recording.
#[derive(Deserialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct RecordOptions {
    /// avfoundation screen device index (macOS) — ignored on Windows.
    pub screen_index: Option<String>,
    /// audio device index/name; None = no audio.
    pub audio_device: Option<String>,
    pub fps: Option<u32>,
    pub capture_cursor: Option<bool>,
    /// optional crop region in physical pixels: [x, y, w, h]
    pub region: Option<[i32; 4]>,
    /// Override the saved codec for this recording only.
    pub codec: Option<String>,
    /// Override the saved output resolution for this recording only.
    pub resolution: Option<String>,
    /// Sample the cursor while recording and zoom the finished video in on wherever it settled.
    pub follow_cursor: Option<bool>,
    /// Desktop physical coordinate that lands on video pixel (0,0).
    ///
    /// Sent from the frontend because that is where the monitor list already lives, and because
    /// the answer differs by platform: avfoundation hands over one display, so the origin is
    /// that display's; gdigrab's `-i desktop` hands over the whole virtual desktop, whose
    /// origin is the top-left of the leftmost/topmost monitor and can be negative. Without it
    /// the cursor samples cannot be placed in the video's own coordinates.
    pub origin: Option<[i32; 2]>,
    /// Physical size of the captured area before any resolution downscale, so the samples can
    /// be scaled to the encoded frame.
    pub capture_size: Option<[u32; 2]>,
    /// Lay the webcam into a corner of the recording. None records the screen alone.
    pub camera: Option<CameraOverlay>,
}

/// Where to show the camera preview: see `camera_preview`.
#[derive(Deserialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct CameraPreviewRequest {
    pub camera: CameraOverlay,
    /// The area being recorded as `[x, y, w, h]` in logical desktop points, top-left origin — the
    /// units windows are placed in.
    pub area: [f64; 4],
    /// The same area in physical pixels, which is what the recording's frame size follows.
    pub capture_size: [u32; 2],
}

/// The webcam in a corner of a screen recording.
#[derive(Deserialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct CameraOverlay {
    /// Device name as ffmpeg lists it. A name rather than an index, because indexes shift whenever
    /// a camera — or a phone — comes or goes.
    pub device: String,
    /// `"s"` | `"m"` | `"l"`
    pub size: String,
    /// `"circle"` | `"rounded"`
    pub shape: String,
    /// `"br"` | `"bl"` | `"tr"` | `"tl"`
    pub corner: String,
}

/// One image queued in the batch optimiser.
#[derive(Serialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct BatchFile {
    pub path: String,
    pub name: String,
    pub size_bytes: u64,
}

/// Emitted once per file while a batch runs.
#[derive(Serialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct BatchProgress {
    pub done: u32,
    pub total: u32,
    pub name: String,
    pub original_size: u64,
    /// 0 when `error` is set.
    pub new_size: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Everything persisted in `settings.json`.
#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct AppSettings {
    /// "source" | "2160" | "1440" | "1080" | "720" | "480" — target output height.
    pub resolution: String,
    /// "h264" | "hevc" | "av1" | "vp9"
    pub codec: String,
    /// Languages text recognition should try, in priority order (BCP-47 tags such as
    /// `vi-VT`, `en-US`). `#[serde(default)]` so a settings file written before OCR existed
    /// still loads.
    #[serde(default = "default_ocr_languages")]
    pub ocr_languages: Vec<String>,
    /// The global shortcut for each capture action, keyed by the ids in `settings::SHORTCUTS`
    /// and written the way Tauri parses accelerators (`Control+Shift+2`).
    ///
    /// A key that is present but empty means the user deliberately unbound that action; a key
    /// that is missing entirely means they have never touched it and it keeps its shipped
    /// default. Keeping those two apart is what lets a new action arrive in a later version
    /// with its default intact, in a settings file written before it existed.
    #[serde(default = "crate::settings::default_shortcuts")]
    pub shortcuts: HashMap<String, String>,
    /// What Enter does at the end of a multi-region capture, once the user has asked not to be
    /// asked again.
    ///
    /// `""` — the shipped state — means ask every time, which is the right default because the
    /// answer depends on the task rather than on taste: regions bound for an AI prompt want
    /// separate files, regions bound for a document want one sheet, and that is the same person
    /// on two different days. `"separate"` and `"combined"` are set only by ticking the box in
    /// that dialog, and cleared again from Settings.
    #[serde(default)]
    pub multi_region_save: String,
    /// Whether new recordings zoom in on wherever the cursor settles. Off by default: it
    /// re-encodes the finished video, which costs time and one generation of quality, and that
    /// is not a trade to make on someone's behalf.
    #[serde(default)]
    pub follow_cursor: bool,
    /// What happens to a fresh screenshot: `"editor"` (the default), `"copy"` or `"save"`.
    ///
    /// The editor opening on every capture is right for annotating and wrong for the people who
    /// capture to paste — for them it is a window to dismiss, every single time.
    #[serde(default = "default_after_capture")]
    pub after_capture: String,
    /// `"png"` | `"jpg"` — the file type new captures are written as.
    ///
    /// Only ever consulted when a capture is first written. Items already in the library keep
    /// the extension they were saved under, so changing this cannot invalidate the paths of
    /// files the user has already shared, linked or opened elsewhere.
    #[serde(default = "default_image_format")]
    pub image_format: String,
    /// Show the webcam in a bubble over recordings, streamer-style. Remembered from the last
    /// recording, like `follow_cursor`.
    #[serde(default)]
    pub camera: bool,
    /// The chosen camera's name, as ffmpeg lists it; empty until one has been picked.
    #[serde(default)]
    pub camera_device: String,
    /// `"s"` | `"m"` | `"l"`
    #[serde(default = "default_camera_size")]
    pub camera_size: String,
    /// `"circle"` | `"rounded"`
    #[serde(default = "default_camera_shape")]
    pub camera_shape: String,
    /// `"br"` | `"bl"` | `"tr"` | `"tl"`
    #[serde(default = "default_camera_corner")]
    pub camera_corner: String,
}

/// Opening the editor stays the default: it is the only option that leaves every other one a
/// click away, and it is what every existing install already does.
fn default_after_capture() -> String {
    "editor".into()
}

fn default_ocr_languages() -> Vec<String> {
    vec!["en-US".into()]
}

/// PNG by default: it is lossless, and a screenshot's first job is to be an exact record of
/// what was on screen. JPEG is offered for the people whose captures are headed somewhere with
/// an upload limit, as a deliberate trade rather than a silent one.
fn default_image_format() -> String {
    "png".into()
}

fn default_camera_size() -> String {
    "m".into()
}

fn default_camera_shape() -> String {
    "circle".into()
}

/// Bottom right, where a streamer's camera usually sits and where it covers the least: menus,
/// tabs and toolbars live along the top and left.
fn default_camera_corner() -> String {
    "br".into()
}

/// One recognised line of text.
#[derive(Serialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct OcrLine {
    pub text: String,
    /// 0..1 from the recogniser. Low values mark lines worth eyeballing rather than trusting.
    pub confidence: f32,
    /// Where the line sat in the image, normalised 0..1 with the origin at the bottom left —
    /// Vision's own convention, passed through rather than converted so there is one place to
    /// reason about it. Kept because a flat list of lines cannot say where a paragraph ended:
    /// that is a question about the vertical gaps between them.
    pub y: f32,
    pub height: f32,
}

#[derive(Serialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct OcrResult {
    /// Every line joined with newlines — what goes on the clipboard.
    pub text: String,
    pub lines: Vec<OcrLine>,
    /// Lines the recogniser was unsure about, so the UI can warn instead of quietly
    /// handing over text that may be wrong.
    pub low_confidence: u32,
}

/// A language the OS recogniser supports, for the settings picker.
#[derive(Serialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct OcrLanguage {
    /// BCP-47 tag passed back to the recogniser.
    pub id: String,
    /// Human-readable name in the user's own locale.
    pub label: String,
}

/// A video codec the installed ffmpeg can actually use, for the settings picker.
#[derive(Serialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct CodecOption {
    pub id: String,
    pub label: String,
    /// Container extension the codec is written into.
    pub ext: String,
    /// Whether the local ffmpeg build has an encoder for it.
    pub available: bool,
    pub note: String,
}

/// Mirrors the backend's `GET /account/status` response.
#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct AccountStatus {
    pub email: String,
    pub subscription_active: bool,
    pub plan_interval: Option<String>, // "monthly" | "annual"
    /// Storage tier id ("5gb", "25gb", …), or None for an account with no subscription.
    /// Defaulted for the same reason as `lapse_grace_days`.
    #[serde(default)]
    pub tier: Option<String>,
    pub current_period_end: Option<String>,
    pub provider: Option<String>, // "paypal" | "payos"
    pub storage_used_bytes: u64,
    pub storage_quota_bytes: u64,
    /// Days after a lapsed subscription before cloud files are swept. Defaulted so an older
    /// server that doesn't send it still deserialises.
    #[serde(default)]
    pub lapse_grace_days: u32,
}

/// What one storage tier costs for one billing interval.
#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct TierPrice {
    pub usd_cents: u32,
    /// Whole dong. VND has no minor unit, so this is not `usd_cents` in another currency.
    pub vnd_amount: u64,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct PricingTier {
    pub id: String,
    pub label: String,
    pub bytes: u64,
    pub monthly: TierPrice,
    pub annual: TierPrice,
}

/// Mirrors `GET /pricing`.
///
/// Fetched rather than compiled in: a price baked into a desktop build cannot be corrected
/// without shipping another build, and the copy the server charges is the only one that
/// counts.
#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct Pricing {
    pub tiers: Vec<PricingTier>,
    #[serde(default)]
    pub lapse_grace_days: u32,
}
