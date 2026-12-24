use crate::library::{file_size, LibraryState};
use crate::models::{
    CameraOverlay, CaptureDevices, CodecOption, DeviceEntry, MediaItem, RecordOptions,
    RecordingState,
};
use crate::settings::SettingsState;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStderr, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};
use tauri::State;

pub struct RecordingSession {
    /// The one ffmpeg writing the whole recording. A pause does not stop it — see `Cut`.
    child: Child,
    /// ffmpeg's stdin, taken out of `child`: `q` finishes the file, and pause and resume are
    /// filter commands written here.
    stdin: ChildStdin,
    id: String,
    file_name: String,
    /// Where the finished recording goes.
    out_path: PathBuf,
    /// Which input timestamp the capture has reached. Pauses are placed against it.
    clock: Arc<InputClock>,
    /// Every pause so far, oldest first. Only the last can still be open.
    cuts: Vec<Cut>,
    /// Whether there is an audio chain to send the pause commands to as well.
    has_audio: bool,
    width: u32,
    height: u32,
    /// Where the cursor was, sampled while recording. Empty unless cursor-follow was asked for.
    cursor: Arc<Mutex<Vec<CursorSample>>>,
    /// Set on stop so the sampling thread ends instead of outliving the recording.
    sampling: Arc<AtomicBool>,
    /// Everything the zoom pass needs to place those samples in the encoded frame.
    zoom: Option<ZoomInput>,
    /// Frame rate the recording was made at. The zoom pass re-encodes and would otherwise
    /// resample a 60 fps capture down to zoompan's default.
    fps: u32,
}

/// One cursor reading: input time in milliseconds (see `InputClock`), and desktop physical
/// position. Placed on the finished video's timeline when the recording stops.
#[derive(Clone, Copy)]
pub struct CursorSample {
    t_ms: u64,
    x: i32,
    y: i32,
}

#[derive(Clone, Copy)]
struct ZoomInput {
    /// Desktop coordinate that lands on video pixel (0,0).
    origin: (i32, i32),
    /// Captured size before any downscale; 0 means "read it off the finished file instead".
    capture: (u32, u32),
}

pub type RecorderState = Mutex<Option<RecordingSession>>;

#[cfg(windows)]
const FFMPEG_EXE: &str = "ffmpeg.exe";
#[cfg(not(windows))]
const FFMPEG_EXE: &str = "ffmpeg";

/// A `Command` that does not flash a console window on Windows.
///
/// Every spawn here is a background helper the user never asked to see. Without this each one
/// pops a console over whatever they were looking at — and recording alone spawns three, so a
/// single capture blinks a black window up three times.
fn quiet(program: impl AsRef<std::ffi::OsStr>) -> Command {
    // Mutated only under `cfg(windows)`, so everywhere else this is an unused `mut` and warns.
    // A warning that fires on one platform and not another is the kind that gets tuned out,
    // taking real ones with it.
    #[cfg_attr(not(windows), allow(unused_mut))]
    let mut cmd = Command::new(program);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    cmd
}

/// Does this path run and report a version?
fn ffmpeg_works(path: &Path) -> bool {
    quiet(path)
        .arg("-version")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

/// Where ffmpeg lives on this machine, or `None` if it is genuinely missing.
///
/// A bare `Command::new("ffmpeg")` only resolves when the process inherits a shell PATH.
/// A bundled `.app` launched from Finder or a LaunchAgent inherits launchd's bare PATH
/// instead, which contains none of the package-manager prefixes — so a perfectly good
/// Homebrew ffmpeg reads as "not installed". The known install prefixes are probed
/// directly to cover that case.
fn resolve_ffmpeg() -> Option<PathBuf> {
    // An explicit override wins, so a user with an unusual install can still point at it.
    if let Some(raw) = std::env::var_os("CAPTURE_STUDIO_FFMPEG") {
        let path = PathBuf::from(raw);
        if ffmpeg_works(&path) {
            return Some(path);
        }
    }

    // A copy shipped next to our own binary, if this build ever bundles one.
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let sidecar = dir.join(FFMPEG_EXE);
            if sidecar.is_file() && ffmpeg_works(&sidecar) {
                return Some(sidecar);
            }
        }
    }

    // Whatever PATH we did inherit — correct when launched from a terminal.
    let bare = PathBuf::from(FFMPEG_EXE);
    if ffmpeg_works(&bare) {
        return Some(bare);
    }

    #[cfg(target_os = "macos")]
    let candidates: &[&str] = &[
        "/opt/homebrew/bin/ffmpeg", // Homebrew on Apple silicon
        "/usr/local/bin/ffmpeg",    // Homebrew on Intel
        "/opt/local/bin/ffmpeg",    // MacPorts
        "/usr/bin/ffmpeg",
    ];
    #[cfg(target_os = "windows")]
    let candidates: &[&str] = &[
        r"C:\ffmpeg\bin\ffmpeg.exe",
        r"C:\ProgramData\chocolatey\bin\ffmpeg.exe",
        r"C:\Program Files\ffmpeg\bin\ffmpeg.exe",
    ];
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    let candidates: &[&str] = &["/usr/bin/ffmpeg", "/usr/local/bin/ffmpeg", "/snap/bin/ffmpeg"];

    for candidate in candidates {
        let path = Path::new(candidate);
        if path.is_file() && ffmpeg_works(path) {
            return Some(path.to_path_buf());
        }
    }

    // Homebrew and winget both drop per-user installs outside the prefixes above.
    if let Some(home) = dirs::home_dir() {
        let user_paths = [
            home.join(".local/bin").join(FFMPEG_EXE),
            home.join("bin").join(FFMPEG_EXE),
            home.join("AppData/Local/Microsoft/WinGet/Links").join(FFMPEG_EXE),
            // Scoop keeps its shims here; without this a scoop install reads as "not found".
            home.join("scoop/shims").join(FFMPEG_EXE),
        ];
        for path in user_paths {
            if path.is_file() && ffmpeg_works(&path) {
                return Some(path);
            }
        }
    }

    None
}

/// Resolution is cached: each probe spawns a process, and this is hit on every device
/// listing, encoder query and recording start.
fn ffmpeg_path() -> Option<&'static PathBuf> {
    static RESOLVED: OnceLock<Option<PathBuf>> = OnceLock::new();
    RESOLVED.get_or_init(resolve_ffmpeg).as_ref()
}

fn ffmpeg() -> Command {
    match ffmpeg_path() {
        Some(path) => quiet(path),
        // Unreachable in practice — callers check availability first — but a command that
        // fails to spawn is a better fallback than a panic.
        None => quiet(FFMPEG_EXE),
    }
}

#[tauri::command]
pub fn check_ffmpeg() -> bool {
    ffmpeg_path().is_some()
}

/// Parse `[N] Name` device lines out of avfoundation's listing: screens, cameras, audio.
///
/// avfoundation lists screens and cameras together as video devices. They are told apart by name —
/// every screen is "Capture screen N" — because a camera offered as a "screen" is how a screen
/// recording turns out to be nothing but the user's face.
fn parse_avf_devices(stderr: &str) -> (Vec<DeviceEntry>, Vec<DeviceEntry>, Vec<DeviceEntry>) {
    let mut screens = Vec::new();
    let mut cameras = Vec::new();
    let mut audio = Vec::new();
    let mut section = 0; // 1 = video, 2 = audio
    for line in stderr.lines() {
        if line.contains("AVFoundation video devices") {
            section = 1;
            continue;
        }
        if line.contains("AVFoundation audio devices") {
            section = 2;
            continue;
        }
        // lines look like: [AVFoundation ...] [1] Capture screen 0
        if let Some((index, name)) = last_bracket_index(line) {
            let entry = DeviceEntry { index, name };
            match section {
                1 if entry.name.starts_with("Capture screen") => screens.push(entry),
                1 => cameras.push(entry),
                2 => audio.push(entry),
                _ => {}
            }
        }
    }
    (screens, cameras, audio)
}

fn last_bracket_index(line: &str) -> Option<(String, String)> {
    // find last occurrence of "[<num>] "
    let bytes = line.as_bytes();
    let mut result = None;
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'[' {
            if let Some(close) = line[i..].find(']') {
                let inner = &line[i + 1..i + close];
                if !inner.is_empty() && inner.chars().all(|c| c.is_ascii_digit()) {
                    let name = line[i + close + 1..].trim().to_string();
                    if !name.is_empty() {
                        result = Some((inner.to_string(), name));
                    }
                }
                i = i + close + 1;
                continue;
            }
        }
        i += 1;
    }
    result
}

#[tauri::command]
pub async fn list_capture_devices() -> CaptureDevices {
    let available = check_ffmpeg();
    if !available {
        return CaptureDevices {
            screens: vec![],
            cameras: vec![],
            audio: vec![],
            ffmpeg_available: false,
        };
    }

    #[cfg(target_os = "macos")]
    {
        let out = ffmpeg()
            .args(["-hide_banner", "-f", "avfoundation", "-list_devices", "true", "-i", ""])
            .output();
        if let Ok(o) = out {
            let stderr = String::from_utf8_lossy(&o.stderr);
            let (screens, cameras, audio) = parse_avf_devices(&stderr);
            return CaptureDevices { screens, cameras, audio, ffmpeg_available: true };
        }
    }

    #[cfg(target_os = "windows")]
    {
        // gdigrab always captures the desktop — expose a single logical screen.
        let mut audio = Vec::new();
        let mut cameras = Vec::new();
        let out = ffmpeg()
            .args(["-hide_banner", "-f", "dshow", "-list_devices", "true", "-i", "dummy"])
            .output();
        if let Ok(o) = out {
            let stderr = String::from_utf8_lossy(&o.stderr);
            for line in stderr.lines() {
                let Some(start) = line.find('"') else { continue };
                let Some(end) = line[start + 1..].find('"') else { continue };
                let name = line[start + 1..start + 1 + end].to_string();
                let entry = DeviceEntry { index: name.clone(), name };
                if line.contains("(audio)") {
                    audio.push(entry);
                } else if line.contains("(video)") {
                    cameras.push(entry);
                }
            }
        }
        return CaptureDevices {
            screens: vec![DeviceEntry { index: "desktop".into(), name: "Entire desktop".into() }],
            cameras,
            audio,
            ffmpeg_available: true,
        };
    }

    #[allow(unreachable_code)]
    CaptureDevices { screens: vec![], cameras: vec![], audio: vec![], ffmpeg_available: available }
}

/// Encoder names this ffmpeg build reports, used to decide which codecs to offer.
///
/// Cached for the same reason `ffmpeg_path` is: the answer cannot change while the app runs —
/// it is a property of the binary on disk — and this is hit by the record dialog opening, by
/// every recording start and by every trim, each time paying a process spawn.
fn available_encoders() -> &'static str {
    static ENCODERS: OnceLock<String> = OnceLock::new();
    ENCODERS.get_or_init(|| {
        ffmpeg()
            .args(["-hide_banner", "-encoders"])
            .output()
            .map(|o| String::from_utf8_lossy(&o.stdout).to_string())
            .unwrap_or_default()
    })
}

/// Pick the concrete ffmpeg encoder for a codec id, preferring hardware where it exists.
///
/// HEVC and AV1 are the reason this is worth doing at all: they roughly halve the file size
/// of the same screen recording versus H.264, but which encoders a given ffmpeg build ships
/// varies a lot, so anything missing is offered as unavailable rather than failing at record
/// time.
fn encoder_for(codec: &str, encoders: &str) -> Option<&'static str> {
    let has = |name: &str| encoders.contains(name);
    match codec {
        "h264" => {
            if has("libx264") {
                Some("libx264")
            } else if has("h264_videotoolbox") {
                Some("h264_videotoolbox")
            } else {
                None
            }
        }
        "hevc" => {
            // Hardware HEVC keeps up with 4K screen capture in realtime; libx265 usually
            // does not, so it is only the fallback.
            if cfg!(target_os = "macos") && has("hevc_videotoolbox") {
                Some("hevc_videotoolbox")
            } else if has("libx265") {
                Some("libx265")
            } else if has("hevc_nvenc") {
                Some("hevc_nvenc")
            } else {
                None
            }
        }
        "av1" => {
            if has("libsvtav1") {
                Some("libsvtav1")
            } else if has("libaom-av1") {
                Some("libaom-av1")
            } else {
                None
            }
        }
        "vp9" => has("libvpx-vp9").then_some("libvpx-vp9"),
        _ => None,
    }
}

fn container_for(codec: &str) -> &'static str {
    match codec {
        "vp9" => "webm",
        _ => "mp4",
    }
}

#[tauri::command]
pub async fn list_video_codecs() -> Vec<CodecOption> {
    let encoders = available_encoders();
    let specs = [
        ("h264", "H.264 · MP4", "Plays everywhere. Largest files."),
        ("hevc", "H.265 / HEVC · MP4", "About half the size of H.264."),
        ("av1", "AV1 · MP4", "Smallest files, slowest to encode."),
        ("vp9", "VP9 · WebM", "Small files, great for the web."),
    ];
    specs
        .iter()
        .map(|(id, label, note)| {
            let enc = encoder_for(id, &encoders);
            CodecOption {
                id: (*id).into(),
                label: (*label).into(),
                ext: container_for(id).into(),
                available: enc.is_some(),
                note: match enc {
                    Some(e) => format!("{note} ({e})"),
                    None => "Not supported by your ffmpeg build".into(),
                },
            }
        })
        .collect()
}

/// Downscale to a target height, never upscale, keeping the aspect ratio and forcing both
/// dimensions even (every codec here needs that for yuv420p).
///
/// The commas inside `min(...)` are escaped because ffmpeg splits a filtergraph on commas.
fn scale_filter(target_h: u32) -> String {
    format!("scale=-2:trunc(min(ih\\,{target_h})/2)*2")
}

/// Video bitrate for the hardware encoders, which take a rate rather than a quality target.
fn bitrate_for(height: u32) -> &'static str {
    match height {
        h if h >= 2160 => "16M",
        h if h >= 1440 => "9M",
        h if h >= 1080 => "5M",
        h if h >= 720 => "2500k",
        _ => "1200k",
    }
}

// ---- Camera ----

/// One way a camera can be opened, as avfoundation lists it.
#[derive(Debug, Clone, Copy, PartialEq)]
struct CameraMode {
    width: u32,
    height: u32,
    min_fps: f64,
    max_fps: f64,
}

/// Modes out of avfoundation's complaint about an unsupported size, whose lines look like
/// `[in#0 @ 0x…] [error]   1280x720@[15.000000 30.000000]fps`.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn parse_camera_modes(stderr: &str) -> Vec<CameraMode> {
    stderr
        .lines()
        .filter_map(|line| {
            let at = line.find("@[")?;
            let size = line[..at].rsplit(char::is_whitespace).next()?;
            let (w, h) = size.split_once('x')?;
            let close = at + line[at..].find(']')?;
            let mut rates = line[at + 2..close].split_whitespace().filter_map(|r| r.parse().ok());
            let min_fps: f64 = rates.next()?;
            let max_fps = rates.next().unwrap_or(min_fps);
            Some(CameraMode { width: w.parse().ok()?, height: h.parse().ok()?, min_fps, max_fps })
        })
        .collect()
}

/// 720p at 30 fps when offered — plenty for a corner of the frame, and cheap to keep running next
/// to a screen encode — otherwise the landscape mode nearest it, at the rate nearest 30.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn pick_camera_mode(modes: &[CameraMode]) -> Option<(u32, u32, f64)> {
    let offers_30 = |m: &CameraMode| m.min_fps <= 30.0 && 30.0 <= m.max_fps;
    let best = modes.iter().min_by_key(|m| {
        (m.height > m.width, !offers_30(m), (m.height as i64 - 720).abs())
    })?;
    let fps = if 30.0 < best.min_fps {
        best.min_fps
    } else if 30.0 > best.max_fps {
        best.max_fps
    } else {
        30.0
    };
    Some((best.width, best.height, fps))
}

/// A size and rate the camera will actually open at.
///
/// avfoundation refuses a camera outright at a size or rate it does not list, and cameras differ:
/// the built-in one offers 1280x720 at 30, a USB webcam or an iPhone may not. Asking for an
/// impossible 1x1 makes ffmpeg print every mode the device has and give up, without capturing.
#[cfg(target_os = "macos")]
fn probe_camera_mode(device: &str) -> Result<(u32, u32, f64), String> {
    let out = ffmpeg()
        .args(["-hide_banner", "-f", "avfoundation", "-video_size", "1x1", "-framerate", "30"])
        .arg("-i")
        .arg(format!("{device}:none"))
        .args(["-frames:v", "1", "-f", "null", "-"])
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("Failed to start ffmpeg: {e}"))?;
    pick_camera_mode(&parse_camera_modes(&String::from_utf8_lossy(&out.stderr)))
        .ok_or_else(|| format!("The camera \u{201c}{device}\u{201d} is not available. Is it still plugged in?"))
}

/// Where and how big the camera sits, in pixels of the screen picture it is laid over.
#[derive(Debug, PartialEq)]
pub(crate) struct CameraLayout {
    pub(crate) w: u32,
    pub(crate) h: u32,
    pub(crate) radius: u32,
    pub(crate) border: u32,
    pub(crate) margin: u32,
}

/// Height of the encoded screen picture: the capture, brought down to the resolution preset when
/// that is smaller, and even. 1080 when the capture size is unknown, which is a better guess than
/// nothing.
pub(crate) fn frame_height(target_h: Option<u32>, capture_h: u32) -> u32 {
    match (target_h, capture_h) {
        (Some(t), c) if c > 0 => t.min(c) & !1,
        (Some(t), _) => t,
        (None, c) if c > 0 => c & !1,
        (None, _) => 1080,
    }
}

/// Shared with `camera_preview`, whose on-screen window has to line up with this exactly.
pub(crate) fn camera_layout(cam: &CameraOverlay, frame_h: u32) -> CameraLayout {
    // Even, because every 4:2:0 frame and overlay offset wants even numbers.
    let even = |v: f64| ((v / 2.0).round() as u32).max(1) * 2;
    let share = match cam.size.as_str() {
        "s" => 0.18,
        "l" => 0.34,
        _ => 0.25,
    };
    let h = even(frame_h as f64 * share).max(64);
    let (w, radius) = if cam.shape == "rounded" {
        (even(h as f64 * 4.0 / 3.0), even(h as f64 * 0.08))
    } else {
        (h, h / 2)
    };
    CameraLayout { w, h, radius, border: even(h as f64 / 60.0), margin: even(frame_h as f64 * 0.03) }
}

/// Alpha of a rounded rectangle filling the frame, with corners of `radius` — a circle when the
/// radius is half the side — antialiased over one pixel.
fn rounded_mask(radius: u32) -> String {
    format!(
        "clip(({radius}-hypot(max(abs(X+0.5-W/2)-(W/2-{radius}),0),\
         max(abs(Y+0.5-H/2)-(H/2-{radius}),0))+0.5)*255,0,255)"
    )
}

/// The `-filter_complex` that lays the camera (input `camera`) over the screen (input 0).
///
/// `screen` is the screen's own chain — crop, downscale — which then no longer goes through `-vf`.
/// The graph ends in the pause gate and the `[v]` label to map. The corner is baked into the file
/// rather than being a window captured along with the screen: nothing can cover it, drag it out of
/// the recorded area or leave it off another app's full-screen space.
/// `source` is where the screen picture comes from, already carrying whatever separator the rest
/// of the chain needs after it: a pad label such as `[0:v]` for a demuxer, or a source filter
/// ending in a comma for ddagrab, which has no input pad of its own.
fn camera_graph(
    source: &str,
    screen: &[String],
    camera: usize,
    cam: &CameraOverlay,
    frame_h: u32,
) -> String {
    let CameraLayout { w, h, radius, border: b, margin: m } = camera_layout(cam, frame_h);
    let crop = if cam.shape == "rounded" {
        "crop='min(iw,ih*4/3)':'min(ih,iw*3/4)'"
    } else {
        "crop='min(iw,ih)':'min(iw,ih)'"
    };
    let x = |inset: u32| {
        if cam.corner.ends_with('l') { inset.to_string() } else { format!("W-w-{inset}") }
    };
    let y = |inset: u32| {
        if cam.corner.starts_with('t') { inset.to_string() } else { format!("H-h-{inset}") }
    };
    let screen_chain = if screen.is_empty() { "null".to_string() } else { screen.join(",") };
    [
        format!("{source}{screen_chain}[screen]"),
        // Mirrored, as every video call shows you to yourself; pointing at something on the right
        // of the screen then points right in the corner too.
        format!("[{camera}:v]{crop},scale={w}:{h},hflip,format=yuva420p[camera]"),
        // The masks are single generated frames. Overlay and alphamerge keep reusing a finished
        // input's last frame, so each mask is drawn once instead of once per video frame — geq
        // run on every frame costs most of a core.
        format!(
            "color=c=black:s={w}x{h}:r=1:d=1,format=gray,geq=lum='{}',trim=end_frame=1[shape]",
            rounded_mask(radius)
        ),
        "[camera][shape]alphamerge[face]".to_string(),
        format!(
            "color=c=white:s={}x{}:r=1:d=1,format=yuva420p,geq=lum=235:cb=128:cr=128:a='{}',\
             trim=end_frame=1[ring]",
            w + 2 * b,
            h + 2 * b,
            rounded_mask(radius + b)
        ),
        format!("[screen][ring]overlay=x={}:y={}:eof_action=repeat[framed]", x(m), y(m)),
        format!(
            "[framed][face]overlay=x={}:y={}:eof_action=repeat,format=yuv420p,{VIDEO_GATE}[v]",
            x(m + b),
            y(m + b)
        ),
    ]
    .join(";")
}

/// Read the real dimensions ffmpeg produced, rather than guessing from the crop rectangle —
/// with a resolution preset the output is deliberately not the same size as the source.
fn probe_dimensions(path: &std::path::Path) -> Option<(u32, u32)> {
    let out = quiet("ffprobe")
        .args([
            "-v",
            "error",
            "-select_streams",
            "v:0",
            "-show_entries",
            "stream=width,height",
            "-of",
            "csv=s=x:p=0",
        ])
        .arg(path)
        .output()
        .ok()?;
    let text = String::from_utf8_lossy(&out.stdout);
    let (w, h) = text.trim().split_once('x')?;
    Some((w.trim().parse().ok()?, h.trim().parse().ok()?))
}

/// Length of a finished file, as a player will report it.
fn probe_duration(path: &Path) -> Option<f64> {
    let out = quiet("ffprobe")
        .args(["-v", "error", "-show_entries", "format=duration", "-of", "csv=p=0"])
        .arg(path)
        .output()
        .ok()?;
    let secs: f64 = String::from_utf8_lossy(&out.stdout).trim().parse().ok()?;
    (secs.is_finite() && secs > 0.0).then_some(secs)
}

// ---- Pause ----
//
// A pause drops frames inside the running ffmpeg rather than stopping it. The first version
// ended ffmpeg on pause, started a new one on resume and joined the pieces afterwards. Every
// resume then lost however long the new ffmpeg took to deliver its first frame — the opening of
// whatever the user did after pressing Resume was missing from the video — and the audio could
// click at every join.
//
// Each stream's filter chain ends in a gate and a shift (`VIDEO_GATE`, `AUDIO_GATE`). The gate is
// `metadata` in select mode on a key no frame carries: with timeline editing switched off it
// passes everything, switched on it drops everything. The shift pulls later timestamps back over
// the hole. Both accept new expressions while ffmpeg runs, as `C<filter> -1 <command> <arg>` lines
// on stdin.
//
// The expressions name *input* timestamps instead of meaning "from now", so audio and video cut
// on the same instant however far apart ffmpeg gets round to the two commands. That needs an
// instant the capture has not reached yet: `InputClock` says where it is, `command_lead` how far
// ahead to aim.

/// The screen source for a Windows recording, as the head of a filter chain.
///
/// gdigrab goes through GDI and cannot keep up with a large display: measured on a 2880x1800
/// laptop it managed 20 fps of the 30 asked for, and 15 with a camera and microphone alongside —
/// recordings came out as slideshows. ddagrab is the Desktop Duplication API, which is what
/// Windows itself offers for this, and reached 29 fps on the same machine under the same load.
///
/// Only when the desktop is a single display. gdigrab's `-i desktop` hands over every monitor as
/// one picture; ddagrab hands over one output, and the offsets a region carries are the virtual
/// desktop's, not that output's. Rather than guess at the mapping, a second monitor keeps the old
/// path, which is slow but right.
#[cfg(target_os = "windows")]
fn screen_source(fps: u32, cursor: bool, region: Option<[i32; 4]>) -> Option<String> {
    if !ddagrab_works() || xcap::Monitor::all().map(|m| m.len()).unwrap_or(0) != 1 {
        return None;
    }
    let mut src = format!(
        "ddagrab=framerate={fps}:draw_mouse={}",
        if cursor { 1 } else { 0 }
    );
    if let Some([x, y, w, h]) = region {
        src.push_str(&format!(":video_size={w}x{h}:offset_x={x}:offset_y={y}"));
    }
    // The frames arrive on the GPU; everything downstream is a CPU filter.
    src.push_str(",hwdownload,format=bgra,");
    Some(src)
}

/// Whether this machine can capture through the Desktop Duplication API at all.
///
/// It needs D3D11, which a remote desktop session or a machine with no usable adapter may not
/// give, and asking costs a process — so it is asked once. One frame to null is enough: a
/// failure to open the device shows up there just as it would in a recording.
#[cfg(target_os = "windows")]
fn ddagrab_works() -> bool {
    static WORKS: OnceLock<bool> = OnceLock::new();
    *WORKS.get_or_init(|| {
        ffmpeg()
            .args(["-hide_banner", "-loglevel", "error"])
            .args(["-init_hw_device", "d3d11va"])
            .args(["-filter_complex", "ddagrab=framerate=5,hwdownload,format=bgra"])
            .args(["-frames:v", "1", "-f", "null", "-"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
    })
}

/// Ends the video chain. ffmpeg names these filters `metadata@gate` and `setpts@shift` — the type
/// is part of the name — and a command has to use the whole thing.
const VIDEO_GATE: &str =
    "metadata@gate=mode=select:key=capture_studio_hold:enable=0,setpts@shift=PTS";
const AUDIO_GATE: &str =
    "ametadata@gate=mode=select:key=capture_studio_hold:enable=0,asetpts@shift=PTS";

/// One pause: the stretch of input time, in seconds, that is left out of the recording.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Cut {
    from: f64,
    /// None while the recording is still paused.
    to: Option<f64>,
}

/// How far past the capture's current timestamp a cut must be placed for `commands` filter
/// commands to have landed before frames reach it.
///
/// ffmpeg looks at stdin once per `-stats_period`, which `start_recording` sets to 50 ms — at the
/// default half second a resume's four commands took two seconds — and takes at most one command
/// per 100 ms. Replies measured 110–130 ms apart. The fixed part is headroom for a busy encoder.
fn command_lead(commands: usize) -> f64 {
    0.2 + 0.15 * commands as f64
}

/// Whole milliseconds, so the gate and the shift quote exactly the same boundary.
fn to_ms(t: f64) -> f64 {
    (t * 1000.0).round() / 1000.0
}

/// The gate's `enable` expression: true inside the latest cut and the one before it.
///
/// ffmpeg reads a command's argument into 255 bytes, so a list of every pause would stop fitting
/// after a handful. Older cuts are long past. The previous one stays because a frame from inside
/// it can still be queued between the demuxer and the filters when the next pause is sent.
fn gate_expr(cuts: &[Cut]) -> String {
    let recent = &cuts[cuts.len().saturating_sub(2)..];
    if recent.is_empty() {
        return "0".into();
    }
    recent
        .iter()
        .map(|c| match c.to {
            Some(to) => format!("gte(t,{:.3})*lt(t,{to:.3})", c.from),
            None => format!("gte(t,{:.3})", c.from),
        })
        .collect::<Vec<_>>()
        .join("+")
}

/// The shift's expression: the closed cuts before the last as one constant, the last spelled out.
///
/// Spelling out the last is what makes it safe to send ahead of that cut: a frame from before it
/// is shifted only by the cuts before it.
fn shift_expr(cuts: &[Cut]) -> String {
    let closed: Vec<(f64, f64)> = cuts.iter().filter_map(|c| c.to.map(|to| (c.from, to))).collect();
    let Some((&(from, to), earlier)) = closed.split_last() else {
        return "PTS".into();
    };
    // Folded from +0.0: an empty `sum()` of f64 is -0.0, which would print as `-0.000`.
    let before = earlier.iter().fold(0.0, |total, (a, b)| total + (b - a));
    format!("PTS-({before:.3}+clip(T-{from:.3},0,{:.3}))/TB", to - from)
}

/// Where input time `t` falls in the finished recording, once every cut before it is gone.
fn recorded_time(t: f64, cuts: &[Cut]) -> f64 {
    let removed: f64 = cuts
        .iter()
        .map(|c| {
            let len = c.to.map_or(f64::INFINITY, |to| to - c.from);
            (t - c.from).max(0.0).min(len)
        })
        .sum();
    (t - removed).max(0.0)
}

fn in_cut(t: f64, cuts: &[Cut]) -> bool {
    cuts.iter().any(|c| t >= c.from && c.to.map_or(true, |to| t < to))
}

/// Which input timestamp the capture has reached, from ffmpeg's own account of it.
///
/// Time since spawn is not it: the input timeline starts at the first captured packet, and
/// avfoundation takes a noticeable part of a second to hand one over. `-debug_ts` prints every
/// packet's timestamp as it is read, so the smallest gap ever seen between our clock and a
/// packet's time is how far the input trails us. Kept per stream, because on Windows video and
/// audio are separate inputs whose timelines each start at their own first packet.
struct InputClock {
    origin: Instant,
    readings: Mutex<ClockReadings>,
}

#[derive(Default)]
struct ClockReadings {
    /// Least `wall - pts` seen, in seconds, for video and for audio.
    lag: [Option<f64>; 2],
    /// The earliest timestamp seen, which is where the finished file starts. Zero, except under
    /// `-copyts`, where timestamps are the host clock's own readings.
    first: Option<f64>,
}

impl InputClock {
    fn new() -> Self {
        InputClock { origin: Instant::now(), readings: Mutex::new(ClockReadings::default()) }
    }

    fn observe(&self, stream: usize, pts: f64) {
        let lag = self.origin.elapsed().as_secs_f64() - pts;
        if let Ok(mut r) = self.readings.lock() {
            r.lag[stream] = Some(r.lag[stream].map_or(lag, |seen| seen.min(lag)));
            r.first = Some(r.first.map_or(pts, |seen| seen.min(pts)));
        }
    }

    /// The furthest any stream can have got by now, or None before the first packet. The
    /// furthest, so that a cut placed after it is still ahead of every stream.
    fn now(&self) -> Option<f64> {
        let wall = self.origin.elapsed().as_secs_f64();
        let r = self.readings.lock().ok()?;
        r.lag.iter().flatten().map(|lag| wall - lag).reduce(f64::max)
    }

    fn first(&self) -> Option<f64> {
        self.readings.lock().ok()?.first
    }

    fn has_video(&self) -> bool {
        self.readings
            .lock()
            .map(|readings| readings.lag[0].is_some())
            .unwrap_or(false)
    }
}

/// Input time `t` as a position in the finished file, which starts at `first` and has every cut
/// taken out.
fn file_time(t: f64, first: f64, cuts: &[Cut]) -> f64 {
    (recorded_time(t, cuts) - recorded_time(first, cuts)).max(0.0)
}

/// Stream and timestamp reported by `-debug_ts`. Demuxer packets are observed after ffmpeg has
/// moved the input to start at zero, which makes that the `t` the gate's expression sees. A
/// filter-source screen capture has no demuxer packet, so its video filter output is used instead.
fn parse_debug_ts(line: &str, filter_source_clock: bool) -> Option<(usize, f64)> {
    fn field<'a>(rest: &'a str, name: &str) -> Option<&'a str> {
        rest.split_whitespace().find_map(|w| w.strip_prefix(name))
    }
    if let Some(start) = line.find("demuxer+ffmpeg -> ") {
        let rest = &line[start..];
        let stream = match field(rest, "type:")? {
            "video" => 0,
            "audio" => 1,
            _ => return None,
        };
        let pts: f64 = field(rest, "pkt_pts_time:")?.parse().ok()?;
        return pts.is_finite().then_some((stream, pts));
    }

    // ddagrab is a filter source, so there is no screen demuxer packet to read. Its output
    // timestamps are still reported by -debug_ts; only use them for that source, since a
    // regular recording's filter output has already had pauses removed from its timestamps.
    if filter_source_clock {
        let start = line.find("filter -> ")?;
        let pts: f64 = field(&line[start..], "pts_time:")?.parse().ok()?;
        return pts.is_finite().then_some((0, pts));
    }
    None
}

/// Read ffmpeg's stderr for the life of the recording: timestamps feed `clock`, and
/// warnings and errors go to the log a failed recording reports from.
///
/// Everything else is dropped. `-debug_ts` alone is several hundred lines a second — hundreds of
/// megabytes an hour on disk — and it would bury the one line that explains a failure.
fn watch_stderr(
    stderr: ChildStderr,
    clock: Arc<InputClock>,
    log: PathBuf,
    filter_source_clock: bool,
) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        let mut log = std::fs::File::create(log).ok();
        for line in BufReader::new(stderr).split(b'\n') {
            let Ok(bytes) = line else { break };
            let line = String::from_utf8_lossy(&bytes);
            if let Some((stream, pts)) = parse_debug_ts(&line, filter_source_clock) {
                clock.observe(stream, pts);
            } else if ["[warning]", "[error]", "[fatal]", "[panic]"]
                .iter()
                .any(|level| line.contains(level))
            {
                if let Some(f) = log.as_mut() {
                    let _ = writeln!(f, "{}", line.trim_end());
                }
            }
        }
    })
}

/// Start the ffmpeg that writes the whole recording, with stdin kept for `q` and for pausing.
fn spawn_recorder(
    args: &[String],
    out: &Path,
    log: PathBuf,
    clock: Arc<InputClock>,
    filter_source_clock: bool,
) -> Result<(Child, ChildStdin, std::thread::JoinHandle<()>), String> {
    let mut child = ffmpeg()
        .args(args)
        .arg(out)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("Failed to start ffmpeg: {e}"))?;
    let stdin = child.stdin.take().ok_or_else(|| "ffmpeg started without a stdin".to_string())?;
    let watcher = child
        .stderr
        .take()
        .map(|stderr| watch_stderr(stderr, clock, log, filter_source_clock))
        .ok_or_else(|| "ffmpeg started without stderr".to_string())?;
    Ok((child, stdin, watcher))
}

async fn wait_for_first_frame(child: &mut Child, clock: &InputClock) -> Result<(), String> {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if clock.has_video() {
            return Ok(());
        }
        if let Some(status) = child
            .try_wait()
            .map_err(|e| format!("Could not check ffmpeg startup: {e}"))?
        {
            return Err(format!(
                "ffmpeg exited before capturing a frame (exit {status})"
            ));
        }
        if Instant::now() >= deadline {
            return Err("Timed out waiting for ffmpeg to capture the first frame".into());
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

impl RecordingSession {
    fn paused(&self) -> bool {
        matches!(self.cuts.last(), Some(Cut { to: None, .. }))
    }

    fn streams(&self) -> usize {
        1 + self.has_audio as usize
    }

    /// `C` rather than `c`, so a command reaches every filter by that name instead of the first.
    fn send(&mut self, commands: &[(&str, &str, String)]) -> Result<(), String> {
        let text: String = commands
            .iter()
            .map(|(target, command, arg)| format!("C{target} -1 {command} {arg}\n"))
            .collect();
        self.stdin
            .write_all(text.as_bytes())
            .and_then(|_| self.stdin.flush())
            .map_err(|e| format!("ffmpeg is no longer listening: {e}"))
    }

    fn gate_commands(&self) -> Vec<(&'static str, &'static str, String)> {
        let expr = gate_expr(&self.cuts);
        let mut out = vec![("metadata@gate", "enable", expr.clone())];
        if self.has_audio {
            out.push(("ametadata@gate", "enable", expr));
        }
        out
    }

    fn shift_commands(&self) -> Vec<(&'static str, &'static str, String)> {
        let expr = shift_expr(&self.cuts);
        let mut out = vec![("setpts@shift", "expr", expr.clone())];
        if self.has_audio {
            out.push(("asetpts@shift", "expr", expr));
        }
        out
    }

    fn pause(&mut self) -> Result<(), String> {
        if self.paused() {
            return Err("That recording is already paused".into());
        }
        let now = self.clock.now();
        if let (Some(Cut { to: Some(to), .. }), Some(t)) = (self.cuts.last(), now) {
            // The shift sent for that resume already counts the whole of the last cut, so no frame
            // from before its end may still be on its way to the filters.
            if t < *to {
                return Err("Still resuming — try again in a moment".into());
            }
        }
        // Before the first frame there is nothing to be ahead of: cut from the very start.
        let from = now.map_or(0.0, |t| to_ms(t + command_lead(self.streams())));
        self.cuts.push(Cut { from, to: None });
        let commands = self.gate_commands();
        self.send(&commands)
    }

    fn resume(&mut self) -> Result<(), String> {
        let Some(&Cut { from, to: None }) = self.cuts.last() else {
            return Err("That recording is not paused".into());
        };
        let now = self.clock.now();
        if now.is_some_and(|t| t < from) {
            return Err("Still pausing — try again in a moment".into());
        }
        let to = now.map_or(0.0, |t| to_ms(t + command_lead(2 * self.streams())));
        if to <= from {
            // Paused and resumed before the capture delivered anything, so nothing was cut.
            self.cuts.pop();
            let commands = self.gate_commands();
            return self.send(&commands);
        }
        if let Some(last) = self.cuts.last_mut() {
            last.to = Some(to);
        }
        // Shift first, gate second. ffmpeg acts on commands in order, so however late they land,
        // no frame gets through the reopened gate before the shift that places it is in effect.
        let mut commands = self.shift_commands();
        commands.extend(self.gate_commands());
        self.send(&commands)
    }

    fn state(&self) -> RecordingState {
        let now = self.clock.now();
        RecordingState {
            recording: true,
            paused: self.paused(),
            live: now.is_some_and(|t| !in_cut(t, &self.cuts)),
            elapsed_ms: now
                .zip(self.clock.first())
                .map_or(0, |(t, first)| (file_time(t, first, &self.cuts) * 1000.0) as u64),
        }
    }
}

/// File name a recording's poster frame gets, alongside the video in the library directory.
fn thumb_name_for(file_name: &str) -> String {
    let stem = std::path::Path::new(file_name)
        .file_stem()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| file_name.to_string());
    format!("{stem}.thumb.jpg")
}

/// Pull one frame out of a recording and write it as a JPEG poster.
///
/// The library used to render each recording with a bare `<video>` tag, which paints nothing
/// in a WKWebView until the clip is played — so every recording looked like the same empty
/// card and there was no way to tell them apart. A real poster file also sidesteps codecs the
/// webview may not decode at all (AV1, and VP9 on older systems), so a card looks the same
/// whichever format the recording was encoded with.
fn make_thumbnail(video: &std::path::Path, out: &std::path::Path, duration_ms: u64) -> bool {
    // A screen recording usually opens on the instant the user hit record — often a menu
    // closing or a still-empty window — so a frame slightly in is more representative. Capped
    // so it can never land past the end of a short clip.
    let seek = (duration_ms as f64 / 1000.0 * 0.15).clamp(0.0, 2.0);
    // Seeking near the end of a very short recording can still land on no frame at all;
    // frame zero always exists, so it is the fallback.
    for ss in [seek, 0.0] {
        let ok = ffmpeg()
            .args(["-y", "-hide_banner", "-loglevel", "error"])
            .args(["-ss", &format!("{ss:.2}")])
            .arg("-i")
            .arg(video)
            .args(["-frames:v", "1"])
            .args(["-vf", &scale_filter(THUMB_HEIGHT)])
            .args(["-q:v", "4"])
            .arg(out)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        if ok && out.exists() && file_size(out) > 0 {
            return true;
        }
        if (ss - 0.0).abs() < f64::EPSILON {
            break;
        }
    }
    false
}

/// Tall enough to stay sharp on a retina library card, small enough to decode instantly.
const THUMB_HEIGHT: u32 = 480;

/// Return the poster path for a recording, generating it if it is missing.
///
/// Recordings made before posters existed have none, and a library folder can be cleaned up
/// by hand, so the gallery asks for one per item rather than assuming `thumbName` is valid.
#[tauri::command]
pub fn ensure_thumbnail(
    lib_state: State<'_, LibraryState>,
    id: String,
) -> Result<Option<String>, String> {
    // Everything ffmpeg needs is read out first: generating a poster takes long enough that
    // holding the library lock across it would stall every other command.
    let (dir, video, thumb, duration_ms) = {
        let lib = lib_state.lock().map_err(|e| e.to_string())?;
        let item = match lib.get(&id) {
            Some(it) if it.kind == "recording" => it,
            _ => return Ok(None),
        };
        let thumb = item.thumb_name.clone().unwrap_or_else(|| thumb_name_for(&item.file_name));
        (
            lib.dir.clone(),
            lib.path_of(&item.file_name),
            thumb,
            item.duration_ms.unwrap_or(0),
        )
    };

    let thumb_path = dir.join(&thumb);
    if !(thumb_path.exists() && file_size(&thumb_path) > 0)
        && !make_thumbnail(&video, &thumb_path, duration_ms)
    {
        return Ok(None);
    }

    lib_state
        .lock()
        .map_err(|e| e.to_string())?
        .update(&id, |it| it.thumb_name = Some(thumb.clone()));
    Ok(Some(thumb_path.to_string_lossy().to_string()))
}

/// How often the cursor is read while recording.
const CURSOR_HZ: u64 = 20;

/// One stretch where the cursor stayed put: hold this centre from `t0` to `t1` seconds.
#[derive(Debug, Clone, Copy, PartialEq)]
struct ZoomSeg {
    t0: f64,
    t1: f64,
    cx: f64,
    cy: f64,
}

/// A run of nearby dwells covered by a single sustained zoom.
///
/// The camera goes in once at the start, **pans** between the dwells without ever coming back
/// out, and pulls out once at the end. Zooming out and straight back in between two dwells a
/// second apart is what made the first version pump in and out for the length of a recording —
/// working at a screen means settle, move, settle, and treating each settle as its own zoom
/// turns an ordinary working rhythm into constant camera movement.
#[derive(Debug, Clone, PartialEq)]
struct ZoomPass {
    dwells: Vec<ZoomSeg>,
}

impl ZoomPass {
    fn t0(&self) -> f64 {
        self.dwells.first().map(|d| d.t0).unwrap_or(0.0)
    }
    fn t1(&self) -> f64 {
        self.dwells.last().map(|d| d.t1).unwrap_or(0.0)
    }
}

/// How far the cursor may wander and still count as staying put, as a fraction of frame width.
const DWELL_RADIUS: f64 = 0.12;
/// Above this speed — as a fraction of frame width per second — the cursor is travelling rather
/// than working, and nothing there is worth cutting in on.
const STILL_SPEED_FRAC: f64 = 0.06;
/// Half-width of the window a sample's speed is measured over. Too short and a single jittery
/// reading reads as movement; too long and the start of a real move is blamed on the dwell
/// before it.
const SPEED_WINDOW_S: f64 = 0.25;
/// A dwell shorter than this is not worth zooming for — the move in and out would be most of it.
const MIN_DWELL_S: f64 = 1.8;
/// Dwells separated by less than this stay inside one zoom and are panned between. Longer than
/// that and the recording has genuinely moved on, so pulling out and showing the whole screen
/// again is the honest thing to do.
const JOIN_GAP_S: f64 = 5.0;
/// A pan further than this share of the frame is worse than a zoom out: at full zoom the picture
/// would race past for most of a second with nothing legible in it.
const MAX_PAN_FRAC: f64 = 0.55;
/// Seconds spent easing in, and again easing out.
const RAMP_S: f64 = 0.5;
/// How far in to go. Past roughly 2x, text that was legible at full size starts to soften,
/// because the pixels being magnified are all there ever were.
const ZOOM: f64 = 1.75;
/// Nothing is zoomed unless at least this share of samples landed inside the frame — a low hit
/// rate means the origin we mapped through was wrong, and zooming would be zooming somewhere
/// arbitrary. Degrading to an untouched video is the safe failure.
const MIN_INSIDE: f64 = 0.6;

/// Reduce a cursor track to the handful of places worth zooming in on.
///
/// Following the cursor continuously is the obvious reading of "follow the cursor" and it is
/// unwatchable: every stray hand movement swings the whole frame. What reads as deliberate is
/// what a human editor does — cut in where something is happening, sit still, pull back out. So
/// the track is searched for stretches where the cursor stayed in one area, and only those
/// become zooms.
fn zoom_passes(samples: &[CursorSample], w: f64, h: f64, duration_s: f64) -> Vec<ZoomPass> {
    if samples.len() < 2 || duration_s < 4.0 || w <= 0.0 || h <= 0.0 {
        return Vec::new();
    }
    let inside = samples
        .iter()
        .filter(|s| {
            (s.x as f64) >= 0.0 && (s.x as f64) < w && (s.y as f64) >= 0.0 && (s.y as f64) < h
        })
        .count();
    if (inside as f64) / (samples.len() as f64) < MIN_INSIDE {
        return Vec::new();
    }

    let span = w * DWELL_RADIUS * 2.0;

    // Classify every sample as moving or still *before* grouping anything.
    //
    // Grouping first and judging the group afterwards is what the two earlier attempts did, and
    // both failed the same way: a run grown until its bounding box bursts always ends somewhere
    // in the middle of the movement that burst it, so the run is part dwell and part transit and
    // no test applied to it as a whole can say which. Speed is a property of a single sample's
    // neighbourhood, so it draws the boundary in the right place and the grouping afterwards is
    // trivial.
    let still_speed = w * STILL_SPEED_FRAC;
    let at = |k: usize| (samples[k].t_ms as f64 / 1000.0, samples[k].x as f64, samples[k].y as f64);
    let still: Vec<bool> = (0..samples.len())
        .map(|k| {
            let (tk, _, _) = at(k);
            // Widened by time rather than by sample count so a dropped sample does not read as
            // a sudden jump.
            let mut a = k;
            while a > 0 && at(a).0 > tk - SPEED_WINDOW_S {
                a -= 1;
            }
            let mut b = k;
            while b + 1 < samples.len() && at(b).0 < tk + SPEED_WINDOW_S {
                b += 1;
            }
            let ((ta, xa, ya), (tb, xb, yb)) = (at(a), at(b));
            let dt = tb - ta;
            dt <= 0.0 || (xb - xa).hypot(yb - ya) / dt < still_speed
        })
        .collect();

    let mut segs: Vec<ZoomSeg> = Vec::new();
    let mut run: Option<(usize, (f64, f64), (f64, f64), (f64, f64), f64)> = None;
    let close = |run: &mut Option<(usize, (f64, f64), (f64, f64), (f64, f64), f64)>,
                     last: usize,
                     segs: &mut Vec<ZoomSeg>| {
        if let Some((first, _, _, sum, n)) = run.take() {
            let t0 = samples[first].t_ms as f64 / 1000.0;
            let t1 = samples[last].t_ms as f64 / 1000.0;
            if t1 - t0 >= MIN_DWELL_S && n > 0.0 {
                segs.push(ZoomSeg { t0, t1, cx: sum.0 / n, cy: sum.1 / n });
            }
        }
    };

    for k in 0..samples.len() {
        let (_, x, y) = at(k);
        if !still[k] {
            close(&mut run, k.saturating_sub(1), &mut segs);
            continue;
        }
        match run.as_mut() {
            // Still, but far enough from where this run started that it is a new place: a
            // cursor can creep a long way without ever exceeding the speed threshold.
            Some((_, lo, hi, _, _)) if hi.0.max(x) - lo.0.min(x) > span || hi.1.max(y) - lo.1.min(y) > span => {
                close(&mut run, k.saturating_sub(1), &mut segs);
                run = Some((k, (x, y), (x, y), (x, y), 1.0));
            }
            Some((_, lo, hi, sum, n)) => {
                *lo = (lo.0.min(x), lo.1.min(y));
                *hi = (hi.0.max(x), hi.1.max(y));
                *sum = (sum.0 + x, sum.1 + y);
                *n += 1.0;
            }
            None => run = Some((k, (x, y), (x, y), (x, y), 1.0)),
        }
    }
    close(&mut run, samples.len() - 1, &mut segs);

    // Too short to outlast its own ramps: it would never reach full zoom and would read as a
    // twitch rather than as a move.
    segs.retain(|d| d.t1 - d.t0 >= 0.6);

    // Group what is left into passages. A gap short enough to pan across stays inside the
    // current passage; anything longer, or further than the eye will follow at full zoom,
    // starts a new one.
    let max_pan = w * MAX_PAN_FRAC;
    let mut passes: Vec<ZoomPass> = Vec::new();
    for d in segs {
        let joins = passes.last().is_some_and(|p| {
            let last = p.dwells.last().expect("a pass is never built empty");
            d.t0 - last.t1 < JOIN_GAP_S
                && (d.cx - last.cx).hypot(d.cy - last.cy) <= max_pan
        });
        if joins {
            passes.last_mut().expect("just checked").dwells.push(d);
        } else {
            passes.push(ZoomPass { dwells: vec![d] });
        }
    }
    // A whole passage still has to be worth the trip in and out.
    passes.retain(|p| p.t1() - p.t0() >= RAMP_S * 2.0 + 0.4);
    passes
}

/// Build the `zoompan` expression for a set of passages.
///
/// Passages are summed rather than nested: they never overlap, so each term is zero outside its
/// own window, and a flat sum avoids an `if()` nested once per passage. `smoothstep` on a
/// trapezoid gives the ease in and out; a linear ramp starts and stops with a visible jerk.
///
/// Inside a passage the zoom is held flat and only the **centre** moves, easing from one dwell
/// to the next across the gap between them. That is the whole point of a passage: the camera
/// pans rather than dropping back out to full frame and coming in again.
///
/// `x`/`y` are the viewport's top-left, so they follow from the centre and the `zoom` value
/// zoompan has already computed for the frame. Clamping them keeps the viewport inside the
/// frame — without it a centre near an edge shows black.
fn zoom_filter(passes: &[ZoomPass], out_w: u32, out_h: u32, fps: u32) -> String {
    let (mut z, mut cx, mut cy) = (String::from("1"), String::new(), String::new());
    for p in passes {
        let (t0, t1) = (p.t0(), p.t1());
        let up = format!("clip((it-{t0:.3})/{RAMP_S:.3},0,1)");
        let down = format!("clip(({t1:.3}-it)/{RAMP_S:.3},0,1)");
        let trap = format!("({up}*{down})");
        let ease = format!("({trap}*{trap}*(3-2*{trap}))");
        let gate = format!("between(it,{t0:.3},{t1:.3})*{ease}");
        z.push_str(&format!("+{gate}*{:.4}", ZOOM - 1.0));

        // The centre path: the first dwell's centre, plus one eased step per move to the next.
        // Each step is 0 before its gap, 1 after it, so they accumulate into a path that sits
        // still on each dwell and travels only in between.
        let first = &p.dwells[0];
        let (mut px, mut py) = (format!("{:.1}", first.cx), format!("{:.1}", first.cy));
        for pair in p.dwells.windows(2) {
            let (from, to) = (&pair[0], &pair[1]);
            // A pan needs a little time even when the dwells nearly touch, or the picture jumps.
            let span = (to.t0 - from.t1).max(0.35);
            let s = format!("clip((it-{:.3})/{span:.3},0,1)", from.t1);
            let step = format!("({s}*{s}*(3-2*{s}))");
            px.push_str(&format!("+{step}*{:.1}", to.cx - from.cx));
            py.push_str(&format!("+{step}*{:.1}", to.cy - from.cy));
        }
        // Multiplied by the same ease as the zoom, so the centre is back at the middle of the
        // frame exactly when the zoom reaches 1 and `x` lands on 0 rather than being clamped there.
        cx.push_str(&format!("+{gate}*(({px})-iw/2)"));
        cy.push_str(&format!("+{gate}*(({py})-ih/2)"));
    }
    let x = format!("max(0,min(iw-iw/zoom,(iw/2{cx})-iw/zoom/2))");
    let y = format!("max(0,min(ih-ih/zoom,(ih/2{cy})-ih/zoom/2))");
    format!("zoompan=z='{z}':x='{x}':y='{y}':d=1:s={out_w}x{out_h}:fps={fps}")
}

/// Re-encode `src` with the zoom applied, returning true only if a finished file came back.
///
/// Deliberately best-effort: every failure path leaves the original recording exactly as it
/// was. A zoom is a nicety, and losing a recording to it would be an appalling trade.
fn render_zoom(src: &Path, filter: &str, fps: u32) -> bool {
    let tmp = src.with_extension("zoom.tmp.mp4");
    let ok = ffmpeg()
        .args(["-y", "-hide_banner", "-loglevel", "error"])
        .arg("-i")
        .arg(src)
        .args(["-vf", filter])
        .args(["-r", &fps.to_string()])
        .args(["-c:v", "libx264", "-preset", "veryfast", "-crf", "20"])
        .args(["-pix_fmt", "yuv420p"])
        // Audio is copied rather than re-encoded: the filter never touches it, and a second
        // AAC pass would cost quality for nothing.
        .args(["-c:a", "copy"])
        .arg(&tmp)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false);
    if ok && tmp.exists() && file_size(&tmp) > 0 && std::fs::rename(&tmp, src).is_ok() {
        return true;
    }
    let _ = std::fs::remove_file(&tmp);
    false
}

#[tauri::command]
pub async fn start_recording(
    app: tauri::AppHandle,
    lib_state: State<'_, LibraryState>,
    rec_state: State<'_, RecorderState>,
    settings_state: State<'_, SettingsState>,
    opts: RecordOptions,
) -> Result<(), String> {
    {
        let guard = rec_state.lock().map_err(|e| e.to_string())?;
        if guard.is_some() {
            return Err("A recording is already in progress".into());
        }
    }

    // Per-recording overrides win, otherwise fall back to what Settings has stored.
    let saved = settings_state.lock().map_err(|e| e.to_string())?.clone();
    let codec = opts.codec.clone().unwrap_or(saved.codec);
    let resolution = opts.resolution.clone().unwrap_or(saved.resolution);

    let encoders = available_encoders();
    let encoder = encoder_for(&codec, &encoders).ok_or_else(|| {
        format!("Your ffmpeg build has no encoder for {codec}. Pick another format in Settings.")
    })?;
    let ext = container_for(&codec);

    let (dir, file_name, out_path) = {
        let lib = lib_state.lock().map_err(|e| e.to_string())?;
        let stamp = chrono::Local::now().format("%Y%m%d-%H%M%S").to_string();
        let file_name = format!("rec-{stamp}.{ext}");
        (lib.dir.clone(), file_name.clone(), lib.path_of(&file_name))
    };

    let fps = opts.fps.unwrap_or(30);
    let cursor = opts.capture_cursor.unwrap_or(true);
    // yuv420p subsamples chroma 2x2, so libx264 and every other 4:2:0 encoder reject an odd
    // width or height outright. `scale_filter` already rounds down, but it is only chained in
    // when the resolution is a number — at "source" nothing else guards parity, and a drag-
    // selected region is odd-sized about half the time. Trim the region instead of scaling it,
    // which costs at most one row or column and keeps the capture pixel-exact.
    let region = opts.region.map(|[x, y, w, h]| [x, y, w.max(0) & !1, h.max(0) & !1]);
    if let Some([_, _, w, h]) = region {
        if w < 2 || h < 2 {
            return Err("That region is too small to record — drag out at least 2x2 pixels.".into());
        }
    }
    let (mut width, mut height) = (0u32, 0u32);
    if let Some([_, _, w, h]) = region {
        width = w as u32;
        height = h as u32;
    }
    let target_h: Option<u32> = resolution.parse::<u32>().ok();
    let has_audio = opts.audio_device.as_ref().map(|a| !a.is_empty()).unwrap_or(false);
    let camera = opts.camera.clone().filter(|c| !c.device.is_empty());
    // Height of the screen picture the camera is laid over, which it is sized against.
    let capture_h = region
        .map(|[_, _, _, h]| h as u32)
        .or(opts.capture_size.map(|[_, h]| h))
        .unwrap_or(0);
    let frame_h = frame_height(target_h, capture_h);
    #[cfg(target_os = "macos")]
    let camera_mode = match &camera {
        Some(cam) => {
            // A suspended camera opens and then never sends a frame, and ffmpeg would sit waiting
            // for the first one: a recording that never starts and a Stop with nothing to stop.
            if crate::camera_preview::camera_suspended(&cam.device) == Some(true) {
                return Err(crate::camera_preview::SUSPENDED.into());
            }
            Some(probe_camera_mode(&cam.device)?)
        }
        None => None,
    };
    // On macOS every avfoundation input — screen, camera, microphone — stamps frames with the host
    // clock. Without -copyts ffmpeg starts each input's timeline at zero on its own, and since the
    // camera opens after the screen, the face would run ahead of the voice. Windows' inputs keep
    // no common clock, so there the camera shares a dshow input with the microphone instead.
    let copy_ts = cfg!(target_os = "macos") && camera.is_some();

    let mut args: Vec<String> = Vec::new();
    macro_rules! arg {
        ($($x:expr),+ $(,)?) => { $( args.push($x.to_string()); )+ };
    }
    // `level+info` tags each line with its severity, which is how `watch_stderr` keeps warnings
    // and errors and drops the rest. `-debug_ts` feeds `InputClock` and prints at info level.
    // `-stats_period` is also how often ffmpeg checks stdin for a pause command.
    arg!("-y", "-hide_banner", "-loglevel", "level+info", "-nostats", "-debug_ts");
    arg!("-stats_period", "0.05");
    if copy_ts {
        arg!("-copyts");
    }

    #[cfg(target_os = "macos")]
    {
        let screen = opts.screen_index.clone().unwrap_or_else(|| "1".into());
        let input = match &opts.audio_device {
            Some(a) if !a.is_empty() => format!("{screen}:{a}"),
            _ => format!("{screen}:none"),
        };
        arg!("-f", "avfoundation");
        arg!("-capture_cursor", if cursor { "1" } else { "0" });
        arg!("-framerate", fps);
        arg!("-i", input);
        // avfoundation always hands over the whole display, so a region (or a picked
        // window's bounds) becomes a crop filter chained ahead of any downscale.
        let mut filters: Vec<String> = Vec::new();
        if let Some([x, y, w, h]) = region {
            filters.push(format!("crop={w}:{h}:{x}:{y}"));
        }
        if let Some(th) = target_h {
            filters.push(scale_filter(th));
        }
        match (&camera, camera_mode) {
            (Some(cam), Some((cam_w, cam_h, cam_fps))) => {
                // nv12 is what cameras hand over natively; asking for it keeps ffmpeg from logging
                // a pixel-format error on every recording.
                arg!("-f", "avfoundation", "-framerate", cam_fps);
                arg!("-video_size", format!("{cam_w}x{cam_h}"), "-pixel_format", "nv12");
                arg!("-i", format!("{}:none", cam.device));
                arg!("-filter_complex", camera_graph("[0:v]", &filters, 1, cam, frame_h));
                arg!("-map", "[v]");
                if has_audio {
                    arg!("-map", "0:a");
                }
            }
            _ => {
                filters.push(VIDEO_GATE.to_string());
                arg!("-vf", filters.join(","));
            }
        }
    }

    #[cfg(target_os = "windows")]
    let dda = screen_source(fps, cursor, region);
    #[cfg(target_os = "windows")]
    let filter_source_clock = dda.is_some();
    #[cfg(not(target_os = "windows"))]
    let filter_source_clock = false;

    #[cfg(target_os = "windows")]
    {
        // ddagrab is a source filter rather than a demuxer, so when it is used there is no screen
        // input at all and the dshow one — if any — becomes input 0 instead of 1.
        match &dda {
            Some(_) => {
                arg!("-init_hw_device", "d3d11va");
            }
            None => {
                arg!("-f", "gdigrab");
                arg!("-framerate", fps);
                arg!("-draw_mouse", if cursor { "1" } else { "0" });
                if let Some([x, y, w, h]) = region {
                    arg!("-offset_x", x, "-offset_y", y);
                    arg!("-video_size", format!("{w}x{h}"));
                }
                arg!("-i", "desktop");
            }
        }
        let audio_spec = opts
            .audio_device
            .as_ref()
            .filter(|a| !a.is_empty())
            .map(|a| format!("audio={a}"));
        match (&camera, &audio_spec) {
            // Camera and microphone come through one dshow input so they share a timeline and the
            // voice stays with the face. The screen is timed on its own as before.
            (Some(cam), Some(a)) => {
                arg!("-f", "dshow", "-rtbufsize", "256M", "-i", format!("video={}:{a}", cam.device));
            }
            (Some(cam), None) => {
                arg!("-f", "dshow", "-rtbufsize", "256M", "-i", format!("video={}", cam.device));
            }
            (None, Some(a)) => {
                arg!("-f", "dshow", "-i", a);
            }
            (None, None) => {}
        }
        // Both grabbers crop as they capture, so only the downscale is left for the filters.
        let mut filters: Vec<String> = Vec::new();
        if let Some(th) = target_h {
            filters.push(scale_filter(th));
        }
        let dshow_idx = if dda.is_some() { 0 } else { 1 };
        let source = dda.clone().unwrap_or_else(|| "[0:v]".to_string());
        match &camera {
            Some(cam) => {
                arg!("-filter_complex", camera_graph(&source, &filters, dshow_idx, cam, frame_h));
                arg!("-map", "[v]");
                if has_audio {
                    arg!("-map", format!("{dshow_idx}:a"));
                }
            }
            None => {
                filters.push(VIDEO_GATE.to_string());
                match &dda {
                    // No input stream to attach -vf to: the picture is made by the graph itself.
                    Some(src) => {
                        arg!("-filter_complex", format!("{src}{}[v]", filters.join(",")));
                        arg!("-map", "[v]");
                        if has_audio {
                            arg!("-map", "0:a");
                        }
                    }
                    None => {
                        arg!("-vf", filters.join(","));
                    }
                }
            }
        }
    }

    // ---- Encoding ----
    arg!("-c:v", encoder);
    let out_h = target_h.unwrap_or(if height > 0 { height } else { 1080 });
    match encoder {
        // Hardware encoders take a bitrate rather than a quality target.
        e if e.ends_with("_videotoolbox") || e.ends_with("_nvenc") => {
            arg!("-b:v", bitrate_for(out_h));
        }
        "libx264" => {
            arg!("-preset", "veryfast", "-crf", "23");
        }
        "libx265" => {
            arg!("-preset", "veryfast", "-crf", "28");
        }
        "libsvtav1" => {
            // preset 8 is the fast end of SVT-AV1; anything slower can't keep up live.
            arg!("-preset", "8", "-crf", "35");
        }
        "libaom-av1" => {
            arg!("-cpu-used", "8", "-crf", "35", "-b:v", "0");
        }
        "libvpx-vp9" => {
            arg!("-deadline", "realtime", "-cpu-used", "5", "-row-mt", "1");
            arg!("-crf", "34", "-b:v", "0");
        }
        _ => {}
    }
    // QuickTime only recognises HEVC in MP4 when it carries the hvc1 tag.
    if codec == "hevc" {
        arg!("-tag:v", "hvc1");
    }
    if codec != "vp9" {
        arg!("-pix_fmt", "yuv420p");
    }

    if has_audio {
        arg!("-af", AUDIO_GATE);
        if codec == "vp9" {
            arg!("-c:a", "libopus", "-b:a", "128k");
        } else {
            arg!("-c:a", "aac", "-b:a", "128k");
        }
    }

    if copy_ts {
        // Under -copyts the file would start at the host clock's current reading. This moves every
        // stream back together, so the first frame lands at zero and nothing shifts relative to
        // anything else.
        arg!("-avoid_negative_ts", "make_zero");
    }

    let clock = Arc::new(InputClock::new());
    let (mut child, stdin, stderr_watcher) = spawn_recorder(
        &args,
        &out_path,
        dir.join("last-record.log"),
        clock.clone(),
        filter_source_clock,
    )?;
    if let Err(start_error) = wait_for_first_frame(&mut child, &clock).await {
        let _ = child.kill();
        let _ = child.wait();
        drop(stdin);
        let _ = stderr_watcher.join();
        let log = std::fs::read_to_string(dir.join("last-record.log")).unwrap_or_default();
        let detail = log.lines().rev().find(|line| !line.trim().is_empty());
        let _ = std::fs::remove_file(&out_path);
        return Err(match detail {
            Some(line) => format!("{start_error}. {line}"),
            None => start_error,
        });
    }
    drop(stderr_watcher);

    // Cursor-follow needs to know where video pixel (0,0) is on the desktop. Without that the
    // samples cannot be placed in the frame, so the option is simply not honoured rather than
    // honoured against a guess.
    //
    // Not with a camera: the zoom pass re-encodes the finished frame, and would sweep the corner
    // the camera sits in out of the picture along with the rest.
    let zoom = (opts.follow_cursor.unwrap_or(false) && camera.is_none())
        .then(|| opts.origin)
        .flatten()
        .map(|[ox, oy]| ZoomInput {
            origin: (ox, oy),
            capture: opts
                .capture_size
                .map(|[w, h]| (w, h))
                .unwrap_or((width, height)),
        });

    let cursor: Arc<Mutex<Vec<CursorSample>>> = Arc::new(Mutex::new(Vec::new()));
    let sampling = Arc::new(AtomicBool::new(zoom.is_some()));
    if zoom.is_some() {
        // Polled on a thread of its own rather than hooked into the OS event stream: a global
        // mouse hook needs Accessibility permission on macOS, which is a second scary system
        // prompt for a cosmetic feature. Polling needs no permission at all and 20 Hz is far
        // more resolution than a zoom that moves once every few seconds can use.
        let (samples, run, handle) = (cursor.clone(), sampling.clone(), app.clone());
        let input = clock.clone();
        std::thread::spawn(move || {
            let step = std::time::Duration::from_millis(1000 / CURSOR_HZ);
            while run.load(Ordering::Relaxed) {
                // Stamped with input time — the timeline the frames themselves carry — and only
                // placed on the video's timeline at stop, once every pause is known. Nothing is
                // taken before the first frame, which is where that timeline starts.
                if let (Some(t), Ok(pos)) = (input.now(), handle.cursor_position()) {
                    if let Ok(mut v) = samples.lock() {
                        v.push(CursorSample {
                            t_ms: (t * 1000.0) as u64,
                            x: pos.x as i32,
                            y: pos.y as i32,
                        });
                    }
                }
                std::thread::sleep(step);
            }
        });
    }

    let session = RecordingSession {
        child,
        stdin,
        id: format!("rec-{}", chrono::Local::now().format("%Y%m%d-%H%M%S%3f")),
        file_name,
        out_path,
        clock,
        cuts: Vec::new(),
        has_audio,
        width,
        height,
        cursor,
        sampling,
        zoom,
        fps,
    };
    *rec_state.lock().map_err(|e| e.to_string())? = Some(session);
    Ok(())
}

/// Wait for ffmpeg to finish the file after `q`, but not forever.
///
/// An ffmpeg that never got its inputs open — a camera that delivers no frames, say — never reads
/// stdin, so `q` goes unheard and a plain `wait` would hang Stop along with it. A real recording
/// flushing its last frames keeps writing, so the wait lasts as long as the file keeps growing and
/// gives up only once it has stood still for `STALLED`.
fn finish_or_kill(child: &mut Child, out: &Path) -> Option<i32> {
    const STALLED: Duration = Duration::from_secs(10);
    let mut size = file_size(out);
    let mut last_growth = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return status.code(),
            Ok(None) => {
                let now = file_size(out);
                if now != size {
                    size = now;
                    last_growth = Instant::now();
                } else if last_growth.elapsed() > STALLED {
                    let _ = child.kill();
                    return child.wait().ok().and_then(|s| s.code());
                }
                std::thread::sleep(Duration::from_millis(100));
            }
            Err(_) => return None,
        }
    }
}

/// Stop keeping frames, a fraction of a second from now, without stopping ffmpeg. See `Cut`.
///
/// Neither this nor resume waits on ffmpeg: both only write a few lines to its stdin, so the lock
/// the stop bar's polling needs is never held for longer than that.
#[tauri::command]
pub async fn pause_recording(rec_state: State<'_, RecorderState>) -> Result<(), String> {
    let mut guard = rec_state.lock().map_err(|e| e.to_string())?;
    guard.as_mut().ok_or_else(|| "No recording in progress".to_string())?.pause()
}

/// Keep frames again from a fraction of a second from now.
#[tauri::command]
pub async fn resume_recording(rec_state: State<'_, RecorderState>) -> Result<(), String> {
    let mut guard = rec_state.lock().map_err(|e| e.to_string())?;
    guard.as_mut().ok_or_else(|| "No recording in progress".to_string())?.resume()
}

/// Whether a recording is running, whether it is paused, and whether frames are being kept.
#[tauri::command]
pub fn recording_state(rec_state: State<RecorderState>) -> RecordingState {
    rec_state
        .lock()
        .ok()
        .and_then(|guard| guard.as_ref().map(RecordingSession::state))
        .unwrap_or_default()
}

#[tauri::command]
pub async fn stop_recording(
    lib_state: State<'_, LibraryState>,
    rec_state: State<'_, RecorderState>,
) -> Result<MediaItem, String> {
    let mut session = {
        let mut guard = rec_state.lock().map_err(|e| e.to_string())?;
        guard.take().ok_or_else(|| "No recording in progress".to_string())?
    };

    // Stopped before the wait below, not after: ffmpeg can take a second or two to flush, and
    // cursor readings from after the last recorded frame would point the zoom at wherever the
    // hand happened to move while the user waited.
    session.sampling.store(false, Ordering::Relaxed);
    // How far the capture got, for the duration should the finished file refuse to be probed.
    let reached = session.clock.now();
    let first = session.clock.first().unwrap_or(0.0);

    // `q` rather than a kill: an MP4 whose moov atom was never written is not a shorter video,
    // it is an unplayable one, and that is the whole recording gone rather than the last frame.
    let _ = session.stdin.write_all(b"q\n").and_then(|_| session.stdin.flush());
    let status_code = finish_or_kill(&mut session.child, &session.out_path);

    let path = session.out_path.clone();
    let exists = path.exists() && file_size(&path) > 0;

    if !exists {
        let log = {
            let lib = lib_state.lock().map_err(|e| e.to_string())?;
            std::fs::read_to_string(lib.dir.join("last-record.log")).unwrap_or_default()
        };
        return Err(format!(
            "Recording failed (ffmpeg exit {status_code:?}). {}",
            log.lines().last().unwrap_or("")
        ));
    }

    // Probed rather than added up: pauses sit on estimated timestamps, and the file is what a
    // player will actually show.
    let duration_ms = probe_duration(&path)
        .or_else(|| reached.map(|t| file_time(t, first, &session.cuts)))
        .map_or(0, |s| (s * 1000.0).round() as u64);

    // The crop rectangle is only a guess at the output size once a resolution preset scales
    // it — and it is 0×0 for a full-screen recording — so read the truth back off the file.
    let (width, height) =
        probe_dimensions(&path).unwrap_or((session.width, session.height));

    // The zoom pass runs before the thumbnail, so the poster frame is taken from the video the
    // user will actually watch rather than from the untouched one.
    if let Some(zi) = session.zoom {
        // Samples are in desktop coordinates; the video's are relative to the captured area and
        // then shrunk by whatever resolution preset applied.
        let cap_w = if zi.capture.0 > 0 { zi.capture.0 } else { width };
        let scale = if cap_w > 0 { width as f64 / cap_w as f64 } else { 1.0 };
        let samples: Vec<CursorSample> = session
            .cursor
            .lock()
            .map(|v| {
                v.iter()
                    // Taken during a pause, so that moment is not in the video at all.
                    .filter(|s| !in_cut(s.t_ms as f64 / 1000.0, &session.cuts))
                    .map(|s| CursorSample {
                        t_ms: (file_time(s.t_ms as f64 / 1000.0, first, &session.cuts) * 1000.0)
                            as u64,
                        x: (((s.x - zi.origin.0) as f64) * scale).round() as i32,
                        y: (((s.y - zi.origin.1) as f64) * scale).round() as i32,
                    })
                    .collect()
            })
            .unwrap_or_default();
        let passes = zoom_passes(
            &samples,
            width as f64,
            height as f64,
            duration_ms as f64 / 1000.0,
        );
        if !passes.is_empty() {
            // Return value ignored on purpose: a zoom that could not be rendered leaves the
            // original recording untouched, which is a worse video but never a lost one.
            let filter = zoom_filter(&passes, width, height, session.fps);
            let _ = render_zoom(&path, &filter, session.fps);
        }
    }

    // Generated here rather than lazily from the gallery so a recording has a picture the
    // moment it lands in the library.
    let thumb = thumb_name_for(&session.file_name);
    let thumb_name =
        make_thumbnail(&path, &path.with_file_name(&thumb), duration_ms).then_some(thumb);

    let item = MediaItem {
        id: session.id.clone(),
        kind: "recording".into(),
        file_name: session.file_name.clone(),
        created_at: chrono::Local::now().format("%Y-%m-%d %H:%M:%S").to_string(),
        note: String::new(),
        width,
        height,
        size_bytes: file_size(&path),
        duration_ms: Some(duration_ms),
        thumb_name,
        draft: false,
        cloud_url: None,
        uploaded_at: None,
    };

    let mut lib = lib_state.lock().map_err(|e| e.to_string())?;
    lib.add(item.clone());
    Ok(item)
}

/// Cut a recording down to `[start_ms, end_ms)`.
///
/// Re-encodes rather than stream-copying. `-c copy` can only cut on keyframes, which at the
/// 2-second GOP these recordings are written with means the cut lands up to two seconds away
/// from where the user put it — and the difference is invisible until they play it back. A
/// re-encode costs time and one generation of quality and lands on the frame they chose.
///
/// `replace` mirrors `optimize_image`: false writes a new library item and leaves the original
/// alone, true overwrites in place. Trimming throws away footage that cannot be recovered, so
/// the caller decides rather than this function assuming.
#[tauri::command]
pub fn trim_video(
    lib_state: State<'_, LibraryState>,
    settings_state: State<'_, SettingsState>,
    id: String,
    start_ms: u64,
    end_ms: u64,
    replace: bool,
) -> Result<MediaItem, String> {
    if end_ms <= start_ms {
        return Err("The end of the trim has to come after its start.".into());
    }
    let duration_ms = end_ms - start_ms;
    if duration_ms < 200 {
        return Err("That trim is shorter than a fifth of a second.".into());
    }

    let (src_path, item, dir) = {
        let lib = lib_state.lock().map_err(|e| e.to_string())?;
        let item = lib.get(&id).ok_or_else(|| "Item not found".to_string())?;
        (lib.path_of(&item.file_name), item, lib.dir.clone())
    };
    if item.kind != "recording" {
        return Err("Only recordings can be trimmed.".into());
    }

    let saved = settings_state.lock().map_err(|e| e.to_string())?.clone();
    let encoders = available_encoders();
    // Keep whatever container the recording already uses: the extension is in the item's file
    // name and in any link the user has already shared.
    let ext = item
        .file_name
        .rsplit_once('.')
        .map(|(_, e)| e.to_string())
        .unwrap_or_else(|| "mp4".into());
    let encoder = encoder_for(&saved.codec, &encoders)
        .filter(|_| container_for(&saved.codec) == ext)
        .or_else(|| encoder_for("h264", &encoders))
        .ok_or_else(|| "Your ffmpeg build has no usable video encoder.".to_string())?;

    let base = item
        .file_name
        .rsplit_once('.')
        .map(|(b, _)| b.to_string())
        .unwrap_or_else(|| item.file_name.clone());
    let stamp = chrono::Local::now().format("%Y%m%d-%H%M%S%3f").to_string();
    // Always written beside the original first. Encoding straight over the source would leave a
    // half-written file if ffmpeg died, and the original would be gone either way.
    let tmp_path = dir.join(format!("{base}-trim-{stamp}.tmp.{ext}"));

    let secs = |ms: u64| format!("{}.{:03}", ms / 1000, ms % 1000);
    let mut cmd = ffmpeg();
    cmd.args(["-y", "-hide_banner", "-loglevel", "error"])
        .args(["-ss", &secs(start_ms)])
        .arg("-i")
        .arg(&src_path)
        .args(["-t", &secs(duration_ms)])
        .args(["-c:v", encoder]);
    match encoder {
        e if e.ends_with("_videotoolbox") || e.ends_with("_nvenc") => {
            cmd.args(["-b:v", bitrate_for(item.height.max(720))]);
        }
        "libx265" => {
            cmd.args(["-preset", "veryfast", "-crf", "28"]);
        }
        "libsvtav1" => {
            cmd.args(["-preset", "8", "-crf", "35"]);
        }
        "libvpx-vp9" => {
            cmd.args(["-deadline", "good", "-cpu-used", "3", "-crf", "34", "-b:v", "0"]);
        }
        _ => {
            cmd.args(["-preset", "veryfast", "-crf", "21"]);
        }
    }
    if ext == "mp4" {
        cmd.args(["-pix_fmt", "yuv420p"]);
    }
    // Re-encoded rather than copied: a stream copy starting mid-packet leaves the audio a
    // fraction ahead of the picture for the whole clip.
    cmd.args(["-c:a", "aac", "-b:a", "128k"]);
    cmd.arg(&tmp_path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());

    let ok = cmd.status().map(|s| s.success()).unwrap_or(false);
    if !ok || !tmp_path.exists() || file_size(&tmp_path) == 0 {
        let _ = std::fs::remove_file(&tmp_path);
        return Err("ffmpeg could not write the trimmed clip.".into());
    }

    let (out_name, out_id) = if replace {
        (item.file_name.clone(), item.id.clone())
    } else {
        (format!("{base}-trim-{stamp}.{ext}"), format!("rec-{stamp}"))
    };
    let out_path = dir.join(&out_name);
    std::fs::rename(&tmp_path, &out_path).map_err(|e| e.to_string())?;

    let (width, height) = probe_dimensions(&out_path).unwrap_or((item.width, item.height));
    // The poster frame is regenerated: the old one was taken from a moment that may no longer
    // be in the clip at all.
    let thumb = thumb_name_for(&out_name);
    let thumb_name =
        make_thumbnail(&out_path, &dir.join(&thumb), duration_ms).then_some(thumb);

    let trimmed = MediaItem {
        id: out_id,
        kind: "recording".into(),
        file_name: out_name,
        created_at: chrono::Local::now().format("%Y-%m-%d %H:%M:%S").to_string(),
        note: item.note.clone(),
        width,
        height,
        size_bytes: file_size(&out_path),
        duration_ms: Some(duration_ms),
        thumb_name,
        draft: false,
        // A trim is a different file from the one that was uploaded, so it carries no link.
        cloud_url: None,
        uploaded_at: None,
    };
    lib_state
        .lock()
        .map_err(|e| e.to_string())?
        .add(trimmed.clone());
    Ok(trimmed)
}

#[tauri::command]
pub fn is_recording(rec_state: State<RecorderState>) -> bool {
    rec_state.lock().map(|g| g.is_some()).unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A cursor parked at one spot for `secs`, sampled at the real rate.
    fn dwell(from_s: f64, secs: f64, x: i32, y: i32) -> Vec<CursorSample> {
        let step = 1000 / CURSOR_HZ;
        let n = ((secs * 1000.0) as u64 / step).max(1);
        (0..n)
            .map(|i| CursorSample { t_ms: (from_s * 1000.0) as u64 + i * step, x, y })
            .collect()
    }

    /// A cursor sweeping across the frame — movement, never settling.
    fn sweep(from_s: f64, secs: f64, x0: i32, x1: i32) -> Vec<CursorSample> {
        let step = 1000 / CURSOR_HZ;
        let n = ((secs * 1000.0) as u64 / step).max(1);
        (0..n)
            .map(|i| CursorSample {
                t_ms: (from_s * 1000.0) as u64 + i * step,
                x: x0 + ((x1 - x0) * i as i32) / n as i32,
                y: 400,
            })
            .collect()
    }

    #[test]
    fn a_cursor_that_settles_becomes_one_zoom_on_that_spot() {
        let p = zoom_passes(&dwell(0.0, 6.0, 300, 200), 1920.0, 1080.0, 6.0);
        assert_eq!(p.len(), 1);
        assert_eq!(p[0].dwells.len(), 1);
        assert!((p[0].dwells[0].cx - 300.0).abs() < 1.0, "cx = {}", p[0].dwells[0].cx);
    }

    #[test]
    fn a_cursor_that_never_settles_gets_no_zoom_at_all() {
        let p = zoom_passes(&sweep(0.0, 10.0, 0, 1900), 1920.0, 1080.0, 10.0);
        assert!(p.is_empty(), "expected nothing, got {p:?}");
    }

    /// The regression this whole rewrite exists for.
    ///
    /// Settle, move, settle is the ordinary rhythm of working at a screen. Treating each settle
    /// as its own zoom pumped the camera all the way out and straight back in between them, for
    /// the length of the recording.
    #[test]
    fn two_nearby_dwells_share_one_zoom_and_pan_between_them() {
        let mut t = dwell(0.0, 4.0, 200, 200);
        t.extend(sweep(4.0, 2.0, 200, 900));
        t.extend(dwell(6.0, 4.0, 900, 300));
        let p = zoom_passes(&t, 1920.0, 1080.0, 10.0);
        assert_eq!(p.len(), 1, "one passage, not two zooms: {p:?}");
        assert_eq!(p[0].dwells.len(), 2, "both dwells inside it: {p:?}");
        assert!(p[0].dwells[0].cx < p[0].dwells[1].cx);
    }

    #[test]
    fn dwells_far_apart_in_time_do_get_separate_zooms() {
        // Out and back, so the cursor is genuinely moving for eight seconds yet ends up near
        // where it began. Sweeping only a short distance over that long would be *slow*, not
        // moving, and would correctly read as one very patient dwell.
        let mut t = dwell(0.0, 4.0, 300, 300);
        t.extend(sweep(4.0, 4.0, 300, 900));
        t.extend(sweep(8.0, 4.0, 900, 300));
        t.extend(dwell(12.0, 4.0, 400, 300));
        let p = zoom_passes(&t, 1920.0, 1080.0, 16.0);
        assert_eq!(p.len(), 2, "an 8s gap means the recording moved on: {p:?}");
    }

    #[test]
    fn a_pan_across_most_of_the_screen_breaks_the_passage_instead() {
        // Close in time, but far enough apart that panning at full zoom would race past.
        let mut t = dwell(0.0, 4.0, 100, 500);
        t.extend(sweep(4.0, 2.0, 100, 1800));
        t.extend(dwell(6.0, 4.0, 1800, 500));
        let p = zoom_passes(&t, 1920.0, 1080.0, 10.0);
        assert_eq!(p.len(), 2, "too far to pan, so pull out instead: {p:?}");
    }

    #[test]
    fn samples_that_land_outside_the_frame_disable_zooming_entirely() {
        let p = zoom_passes(&dwell(0.0, 6.0, -4000, -4000), 1920.0, 1080.0, 6.0);
        assert!(p.is_empty(), "a bad origin must degrade to no zoom, got {p:?}");
    }

    #[test]
    fn a_recording_too_short_to_zoom_in_and_out_of_is_left_alone() {
        let p = zoom_passes(&dwell(0.0, 3.0, 300, 300), 1920.0, 1080.0, 3.0);
        assert!(p.is_empty(), "{p:?}");
    }

    #[test]
    fn the_filter_holds_zoom_at_one_outside_every_passage() {
        let p = [ZoomPass { dwells: vec![ZoomSeg { t0: 2.0, t1: 6.0, cx: 400.0, cy: 300.0 }] }];
        let f = zoom_filter(&p, 1280, 720, 30);
        assert!(f.starts_with("zoompan=z='1+between(it,2.000,6.000)"), "{f}");
        assert!(f.contains(":s=1280x720:fps=30"), "{f}");
        assert!(f.contains("max(0,min(iw-iw/zoom"), "{f}");
        assert!(f.contains("max(0,min(ih-ih/zoom"), "{f}");
    }

    #[test]
    fn one_passage_means_one_zoom_gate_however_many_dwells_it_holds() {
        let p = [ZoomPass {
            dwells: vec![
                ZoomSeg { t0: 1.0, t1: 4.0, cx: 100.0, cy: 100.0 },
                ZoomSeg { t0: 6.0, t1: 9.0, cx: 700.0, cy: 400.0 },
            ],
        }];
        let f = zoom_filter(&p, 1280, 720, 30);
        // The zoom expression gates once — the camera goes in and out a single time.
        let z = f.split(":x=").next().unwrap();
        assert_eq!(z.matches("between(it,").count(), 1, "one gate in z: {z}");
        // And the centre travels: the second dwell contributes a step term.
        assert!(f.contains("+700.0-100.0") || f.contains("*600.0"), "pan step missing: {f}");
        assert!(!f.contains("if("), "nesting per passage is what the sum exists to avoid");
    }

    #[test]
    fn cameras_are_not_offered_as_screens() {
        let listing = "[AVFoundation indev @ 0x1] AVFoundation video devices:\n\
                       [AVFoundation indev @ 0x1] [0] FaceTime HD Camera\n\
                       [AVFoundation indev @ 0x1] [1] Capture screen 0\n\
                       [AVFoundation indev @ 0x1] AVFoundation audio devices:\n\
                       [AVFoundation indev @ 0x1] [0] MacBook Pro Microphone\n";
        let (screens, cameras, audio) = parse_avf_devices(listing);
        let names = |d: &[DeviceEntry]| d.iter().map(|e| e.name.clone()).collect::<Vec<_>>();
        assert_eq!(names(&screens), ["Capture screen 0"]);
        assert_eq!(names(&cameras), ["FaceTime HD Camera"]);
        assert_eq!(names(&audio), ["MacBook Pro Microphone"]);
    }

    #[test]
    fn the_camera_opens_at_720p_30_when_it_offers_that() {
        // The built-in camera's real listing.
        let listing = "[in#0 @ 0xa] [error] Supported modes:\n\
                       [in#0 @ 0xa] [error]   1920x1080@[15.000000 30.000000]fps\n\
                       [in#0 @ 0xa] [error]   1280x720@[15.000000 30.000000]fps\n\
                       [in#0 @ 0xa] [error]   1080x1920@[15.000000 30.000000]fps\n\
                       [in#0 @ 0xa] [error]   1552x1552@[15.000000 30.000000]fps\n";
        let modes = parse_camera_modes(listing);
        assert_eq!(modes.len(), 4);
        assert_eq!(pick_camera_mode(&modes), Some((1280, 720, 30.0)));
    }

    #[test]
    fn a_camera_without_that_mode_gets_the_nearest_landscape_one() {
        let modes = [
            CameraMode { width: 1080, height: 1920, min_fps: 30.0, max_fps: 30.0 },
            CameraMode { width: 1920, height: 1080, min_fps: 60.0, max_fps: 60.0 },
        ];
        assert_eq!(pick_camera_mode(&modes), Some((1920, 1080, 60.0)));
        assert_eq!(pick_camera_mode(&[]), None);
    }

    #[test]
    fn the_camera_sits_in_the_chosen_corner_at_even_sizes() {
        let cam = |corner: &str, shape: &str| CameraOverlay {
            device: "Cam".into(),
            size: "m".into(),
            shape: shape.into(),
            corner: corner.into(),
        };
        let circle = camera_layout(&cam("br", "circle"), 1080);
        assert_eq!((circle.w, circle.h, circle.radius), (270, 270, 135));
        assert!(circle.border % 2 == 0 && circle.margin % 2 == 0, "{circle:?}");
        assert_eq!(camera_layout(&cam("tl", "rounded"), 1080).w, 360);

        let br = camera_graph("[0:v]", &[], 1, &cam("br", "circle"), 1080);
        assert!(br.starts_with("[0:v]null[screen];[1:v]"), "{br}");
        assert!(br.contains("overlay=x=W-w-") && br.contains(":y=H-h-"), "{br}");
        assert!(br.ends_with(&format!("{VIDEO_GATE}[v]")), "{br}");

        let tl = camera_graph("[0:v]", &["crop=100:100:0:0".into()], 1, &cam("tl", "rounded"), 1080);
        assert!(tl.starts_with("[0:v]crop=100:100:0:0[screen]"), "{tl}");
        assert!(!tl.contains("W-w-") && !tl.contains("H-h-"), "{tl}");
    }

    #[test]
    fn file_time_starts_at_the_first_frame_and_skips_cuts() {
        let cuts = [Cut { from: 102.0, to: Some(105.0) }];
        assert_eq!(file_time(101.0, 100.0, &cuts), 1.0);
        assert_eq!(file_time(106.0, 100.0, &cuts), 3.0);
        // Paused before the first frame arrived: the file starts where the cut ends.
        assert_eq!(file_time(106.0, 100.0, &[Cut { from: 0.0, to: Some(104.0) }]), 2.0);
    }

    #[test]
    fn a_debug_ts_line_gives_its_stream_and_input_time() {
        let line = "[aist#0:1/pcm_s16le @ 0xb44c08300] [info] demuxer+ffmpeg -> ist_index:0:1 \
                    type:audio pkt_pts:1024 pkt_pts_time:0.0213333 pkt_dts:1024 \
                    pkt_dts_time:0.0213333 duration:1024 duration_time:0.0213333 off:0 off_time:0";
        assert_eq!(parse_debug_ts(line, false), Some((1, 0.0213333)));
        // The same packet a stage earlier, before the input was moved to start at zero.
        assert_eq!(
            parse_debug_ts(&line.replace("demuxer+ffmpeg", "demuxer+tsfixup"), false),
            None
        );
        assert_eq!(
            parse_debug_ts(&line.replace("0.0213333", "NOPTS"), false),
            None
        );
        assert_eq!(
            parse_debug_ts("[error] Error opening output file", false),
            None
        );
    }

    #[test]
    fn a_filter_source_debug_ts_line_gives_its_video_time() {
        let line = "[fc#0 @ 0x1] [info] filter -> pts:7 pts_time:1.4 exact:7.000000 time_base:1/5";
        assert_eq!(parse_debug_ts(line, true), Some((0, 1.4)));
        assert_eq!(parse_debug_ts(line, false), None);
        assert_eq!(
            parse_debug_ts(&line.replace("1.4", "NOPTS"), true),
            None
        );
    }

    #[test]
    fn cut_time_is_missing_from_the_recording() {
        let cuts = [Cut { from: 2.0, to: Some(5.0) }, Cut { from: 8.0, to: None }];
        assert_eq!(recorded_time(1.0, &cuts), 1.0);
        assert_eq!(recorded_time(3.0, &cuts), 2.0, "inside a cut, time holds at its start");
        assert_eq!(recorded_time(6.0, &cuts), 3.0);
        assert_eq!(recorded_time(20.0, &cuts), 5.0, "an open cut swallows everything after it");
        assert!(in_cut(2.0, &cuts) && !in_cut(5.0, &cuts) && in_cut(9.0, &cuts));
    }

    #[test]
    fn the_gate_names_only_the_last_two_cuts_so_it_always_fits_ffmpegs_buffer() {
        let cuts: Vec<Cut> = (0..40)
            .map(|i| {
                let from = 36_000.0 + i as f64 * 10.0;
                Cut { from, to: Some(from + 5.0) }
            })
            .collect();
        let gate = gate_expr(&cuts);
        assert_eq!(gate.matches("gte(").count(), 2, "{gate}");
        assert!(gate.len() < 255, "{gate}");
        assert!(shift_expr(&cuts).len() < 255);
        assert_eq!(gate_expr(&[]), "0");
        assert_eq!(gate_expr(&[Cut { from: 1.5, to: None }]), "gte(t,1.500)");
    }

    #[test]
    fn the_shift_carries_every_earlier_cut_as_one_constant() {
        let cuts = [Cut { from: 2.0, to: Some(5.0) }, Cut { from: 8.0, to: Some(9.5) }];
        assert_eq!(shift_expr(&cuts), "PTS-(3.000+clip(T-8.000,0,1.500))/TB");
        assert_eq!(shift_expr(&cuts[..1]), "PTS-(0.000+clip(T-2.000,0,3.000))/TB");
        assert_eq!(shift_expr(&[Cut { from: 2.0, to: None }]), "PTS");
    }

    #[test]
    fn passages_are_summed_not_nested() {
        let p = [
            ZoomPass { dwells: vec![ZoomSeg { t0: 1.0, t1: 5.0, cx: 100.0, cy: 100.0 }] },
            ZoomPass { dwells: vec![ZoomSeg { t0: 12.0, t1: 16.0, cx: 900.0, cy: 500.0 }] },
        ];
        let f = zoom_filter(&p, 1280, 720, 30);
        assert_eq!(f.matches("between(it,").count(), 6, "2 per expression, 3 expressions");
    }
}
