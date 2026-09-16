//! A live view of the webcam on screen, exactly where the recording will composite it.
//!
//! The camera goes into the video through ffmpeg (`recorder::camera_graph`), which on its own
//! leaves the person recording blind: they cannot see their framing, nor which corner they will
//! end up in. So while a camera is chosen, a borderless window shows it in that very corner. The
//! screen capture records the window as well, but the composite is drawn over the same spot a
//! couple of pixels larger on every side, so the finished video shows the composite alone.
//!
//! Native AVFoundation rather than the web view's `getUserMedia`: WKWebView found the camera and
//! then rejected it with `OverconstrainedError` for even a bare `{video: true}`, without ever
//! asking for permission.

use crate::models::CameraPreviewRequest;
use crate::recorder::{camera_layout, frame_height};
use crate::settings::SettingsState;
use tauri::{AppHandle, State};

/// Where the preview window goes: logical points, top-left origin, desktop coordinates.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PreviewFrame {
    pub x: f64,
    pub y: f64,
    pub w: f64,
    pub h: f64,
    pub radius: f64,
    pub border: f64,
}

/// What to tell someone whose camera macOS has switched off.
pub const SUSPENDED: &str = "The camera is switched off — macOS does that to the built-in \
    camera while the MacBook's lid is closed. Open the lid, or pick another camera.";

/// Pixels of the encoded frame the preview is kept inside the composite's ring, so that no edge
/// of the captured preview can show from underneath it.
const INSET_PX: f64 = 2.0;

/// The composite's ring from `camera_layout`, mapped from encoded-frame pixels back onto the
/// screen area being recorded.
pub fn preview_frame(req: &CameraPreviewRequest, resolution: &str) -> PreviewFrame {
    let [ax, ay, aw, ah] = req.area;
    let frame_h = frame_height(resolution.parse().ok(), req.capture_size[1]);
    let l = camera_layout(&req.camera, frame_h);
    // Logical points per pixel of the encoded frame. The downscale keeps the aspect ratio, so one
    // factor serves both axes.
    let f = ah / frame_h as f64;
    let ring_w = (l.w + 2 * l.border) as f64;
    let ring_h = (l.h + 2 * l.border) as f64;
    let margin = l.margin as f64;
    let left = if req.camera.corner.ends_with('l') { margin } else { aw / f - margin - ring_w };
    let top = if req.camera.corner.starts_with('t') { margin } else { ah / f - margin - ring_h };
    PreviewFrame {
        x: ax + (left + INSET_PX) * f,
        y: ay + (top + INSET_PX) * f,
        w: (ring_w - 2.0 * INSET_PX) * f,
        h: (ring_h - 2.0 * INSET_PX) * f,
        radius: ((l.radius + l.border) as f64 - INSET_PX).max(0.0) * f,
        border: l.border as f64 * f,
    }
}

/// Show the preview for `request`, or move and restyle the one already showing.
///
/// The first call asks macOS for camera access if it has never been asked, and waits for the
/// answer, which is why this is async.
#[tauri::command]
pub async fn show_camera_preview(
    app: AppHandle,
    settings_state: State<'_, SettingsState>,
    request: CameraPreviewRequest,
) -> Result<(), String> {
    let resolution = settings_state.lock().map_err(|e| e.to_string())?.resolution.clone();
    let frame = preview_frame(&request, &resolution);
    imp::show(&app, request.camera.device, frame)
}

#[tauri::command]
pub async fn hide_camera_preview(app: AppHandle) -> Result<(), String> {
    imp::hide(&app)
}

#[cfg(target_os = "macos")]
pub use imp::{camera_suspended, ensure_access, hide_on_main, is_running, show_on_main};

#[cfg(target_os = "macos")]
mod imp {
    use super::PreviewFrame;
    use block2::RcBlock;
    use objc2::rc::Retained;
    use objc2::runtime::Bool;
    use objc2::{MainThreadMarker, MainThreadOnly};
    use objc2_app_kit::{
        NSBackingStoreType, NSColor, NSScreen, NSStatusWindowLevel, NSWindow,
        NSWindowCollectionBehavior, NSWindowStyleMask,
    };
    use objc2_av_foundation::{
        AVAuthorizationStatus, AVCaptureDevice, AVCaptureDeviceInput, AVCaptureSession,
        AVCaptureSessionPreset1280x720, AVCaptureVideoPreviewLayer,
        AVLayerVideoGravityResizeAspectFill, AVMediaTypeVideo,
    };
    use objc2_foundation::{NSPoint, NSRect, NSSize};
    use objc2_quartz_core::CAAutoresizingMask;
    use std::cell::RefCell;
    use std::sync::mpsc;
    use std::time::Duration;
    use tauri::AppHandle;

    struct Preview {
        device: String,
        window: Retained<NSWindow>,
        session: Retained<AVCaptureSession>,
        layer: Retained<AVCaptureVideoPreviewLayer>,
    }

    thread_local! {
        /// Only ever touched on the main thread, which is where AppKit wants its windows.
        static PREVIEW: RefCell<Option<Preview>> = const { RefCell::new(None) };
    }

    /// Starting and stopping a session both block for a noticeable moment, and Apple's guidance is
    /// to do them off the main thread. The binding does not mark the session `Send`.
    struct SendSession(Retained<AVCaptureSession>);
    unsafe impl Send for SendSession {}

    fn on_main<T: Send + 'static>(
        app: &AppHandle,
        work: impl FnOnce(MainThreadMarker) -> T + Send + 'static,
    ) -> Result<T, String> {
        let (tx, rx) = mpsc::channel();
        app.run_on_main_thread(move || {
            let mtm = MainThreadMarker::new().expect("run_on_main_thread runs on the main thread");
            let _ = tx.send(work(mtm));
        })
        .map_err(|e| e.to_string())?;
        rx.recv_timeout(Duration::from_secs(5))
            .map_err(|_| "The camera preview did not respond".to_string())
    }

    /// Ask for camera access if it has never been asked — the one prompt macOS shows — and wait.
    pub fn ensure_access() -> Result<(), String> {
        let video = unsafe { AVMediaTypeVideo }.ok_or("This Mac offers no video capture")?;
        let granted = match unsafe { AVCaptureDevice::authorizationStatusForMediaType(video) } {
            AVAuthorizationStatus::Authorized => true,
            AVAuthorizationStatus::NotDetermined => {
                let (tx, rx) = mpsc::channel();
                let answered = RcBlock::new(move |ok: Bool| {
                    let _ = tx.send(ok.as_bool());
                });
                unsafe {
                    AVCaptureDevice::requestAccessForMediaType_completionHandler(video, &answered)
                };
                // Generous: this waits on a person reading a system prompt.
                rx.recv_timeout(Duration::from_secs(300)).unwrap_or(false)
            }
            _ => false,
        };
        if granted {
            Ok(())
        } else {
            Err("Camera access is blocked. Allow Capture Studio under System Settings → Privacy \
                 & Security → Camera, then choose the camera again."
                .into())
        }
    }

    pub fn show(app: &AppHandle, device: String, frame: PreviewFrame) -> Result<(), String> {
        ensure_access()?;
        if camera_suspended(&device) == Some(true) {
            return Err(super::SUSPENDED.into());
        }
        on_main(app, move |mtm| show_on_main(mtm, &device, frame))?
    }

    fn find_camera(device: &str) -> Result<Retained<AVCaptureDevice>, String> {
        let video = unsafe { AVMediaTypeVideo }.ok_or("This Mac offers no video capture")?;
        // Deprecated in favour of a discovery session, which needs a list of device types kept up
        // to date by hand. This lists every camera, which is what ffmpeg's listing shows too.
        #[allow(deprecated)]
        let devices = unsafe { AVCaptureDevice::devicesWithMediaType(video) };
        devices
            .iter()
            .find(|d| unsafe { d.localizedName() }.to_string() == device)
            .ok_or_else(|| format!("The camera \u{201c}{device}\u{201d} is not connected."))
    }

    /// Whether macOS has switched the camera off, or None if it is not connected.
    ///
    /// The built-in camera is suspended while the lid is closed. It still opens without complaint
    /// and then never delivers a frame: the preview stays black, and ffmpeg waits forever for the
    /// first frame of a recording that therefore never starts. So both check this first.
    pub fn camera_suspended(device: &str) -> Option<bool> {
        find_camera(device).ok().map(|camera| unsafe { camera.isSuspended() })
    }

    pub fn hide(app: &AppHandle) -> Result<(), String> {
        on_main(app, |_| hide_on_main())
    }

    pub fn show_on_main(mtm: MainThreadMarker, device: &str, frame: PreviewFrame) -> Result<(), String> {
        let rect = cocoa_rect(mtm, frame);
        let same_camera = PREVIEW.with_borrow(|p| p.as_ref().is_some_and(|p| p.device == device));
        if !same_camera {
            hide_on_main();
            let preview = open(mtm, device, rect)?;
            PREVIEW.with_borrow_mut(|p| *p = Some(preview));
        }
        PREVIEW.with_borrow(|p| {
            if let Some(p) = p {
                p.window.setFrame_display(rect, true);
                p.layer.setCornerRadius(frame.radius);
                p.layer.setBorderWidth(frame.border);
            }
        });
        Ok(())
    }

    pub fn hide_on_main() {
        if let Some(p) = PREVIEW.with_borrow_mut(|p| p.take()) {
            p.window.close();
            let stopping = SendSession(p.session);
            std::thread::spawn(move || {
                let stopping = stopping;
                unsafe { stopping.0.stopRunning() }
            });
        }
    }

    /// Whether a preview is up and its camera running. For the terminal check in `examples/`.
    pub fn is_running() -> Option<bool> {
        PREVIEW.with_borrow(|p| p.as_ref().map(|p| unsafe { p.session.isRunning() }))
    }

    /// Top-left-origin desktop points, as Tauri and the monitor list give them, to AppKit's
    /// bottom-left origin on the primary screen with y pointing up.
    fn cocoa_rect(mtm: MainThreadMarker, f: PreviewFrame) -> NSRect {
        let primary_h = NSScreen::screens(mtm).firstObject().map_or(0.0, |s| s.frame().size.height);
        NSRect::new(NSPoint::new(f.x, primary_h - f.y - f.h), NSSize::new(f.w, f.h))
    }

    fn open(mtm: MainThreadMarker, device: &str, rect: NSRect) -> Result<Preview, String> {
        let camera = find_camera(device)?;
        let input = unsafe { AVCaptureDeviceInput::deviceInputWithDevice_error(&camera) }
            .map_err(|e| e.localizedDescription().to_string())?;

        let session = unsafe { AVCaptureSession::new() };
        unsafe {
            if !session.canAddInput(&input) {
                return Err(format!("The camera \u{201c}{device}\u{201d} could not be opened."));
            }
            session.addInput(&input);
            if session.canSetSessionPreset(AVCaptureSessionPreset1280x720) {
                session.setSessionPreset(AVCaptureSessionPreset1280x720);
            }
        }

        let layer = unsafe { AVCaptureVideoPreviewLayer::layerWithSession(&session) };
        unsafe {
            if let Some(gravity) = AVLayerVideoGravityResizeAspectFill {
                layer.setVideoGravity(gravity);
            }
            // Mirrored like the composite (`camera_graph` flips it too), so the preview and the
            // video agree.
            if let Some(connection) = layer.connection() {
                if connection.isVideoMirroringSupported() {
                    connection.setAutomaticallyAdjustsVideoMirroring(false);
                    connection.setVideoMirrored(true);
                }
            }
        }
        layer.setMasksToBounds(true);
        layer.setBorderColor(Some(&NSColor::whiteColor().CGColor()));
        layer.setAutoresizingMask(
            CAAutoresizingMask::LayerWidthSizable | CAAutoresizingMask::LayerHeightSizable,
        );

        let window = unsafe {
            NSWindow::initWithContentRect_styleMask_backing_defer(
                NSWindow::alloc(mtm),
                rect,
                NSWindowStyleMask::Borderless,
                NSBackingStoreType::Buffered,
                false,
            )
        };
        unsafe { window.setReleasedWhenClosed(false) };
        window.setOpaque(false);
        window.setBackgroundColor(Some(&NSColor::clearColor()));
        window.setHasShadow(false);
        // Nothing here to click — the corner is chosen in the record dialog — and a window that
        // took clicks would swallow the ones meant for the app being recorded.
        window.setIgnoresMouseEvents(true);
        window.setLevel(NSStatusWindowLevel);
        // On every space, including another app's full-screen one, which is exactly where a
        // product demo tends to be recorded.
        window.setCollectionBehavior(
            NSWindowCollectionBehavior::CanJoinAllSpaces
                | NSWindowCollectionBehavior::FullScreenAuxiliary
                | NSWindowCollectionBehavior::Stationary
                | NSWindowCollectionBehavior::IgnoresCycle,
        );
        let view = window.contentView().ok_or("The camera preview has no content view")?;
        view.setWantsLayer(true);
        let root = view.layer().ok_or("The camera preview has no layer")?;
        layer.setFrame(root.bounds());
        root.addSublayer(&layer);
        window.orderFrontRegardless();

        let starting = SendSession(session.clone());
        std::thread::spawn(move || {
            let starting = starting;
            unsafe { starting.0.startRunning() }
        });
        Ok(Preview { device: device.to_string(), window, session, layer })
    }
}

#[cfg(not(target_os = "macos"))]
mod imp {
    use super::PreviewFrame;
    use tauri::AppHandle;

    // No preview on Windows yet. The camera still goes into the recording; it is just not shown
    // on screen while recording.
    pub fn show(_: &AppHandle, _: String, _: PreviewFrame) -> Result<(), String> {
        Ok(())
    }

    pub fn hide(_: &AppHandle) -> Result<(), String> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::CameraOverlay;

    fn request(corner: &str) -> CameraPreviewRequest {
        CameraPreviewRequest {
            camera: CameraOverlay {
                device: "Cam".into(),
                size: "m".into(),
                shape: "circle".into(),
                corner: corner.into(),
            },
            // This Mac's display: 3456x2234 pixels at a scale of 2.
            area: [0.0, 0.0, 1728.0, 1117.0],
            capture_size: [3456, 2234],
        }
    }

    #[test]
    fn the_preview_sits_just_inside_the_composites_ring() {
        let frame_h = frame_height(None, 2234);
        let l = camera_layout(&request("br").camera, frame_h);
        let f = 1117.0 / frame_h as f64;
        let ring = (l.w + 2 * l.border) as f64 * f;
        let margin = l.margin as f64 * f;

        let br = preview_frame(&request("br"), "source");
        assert!((br.x + br.w - (1728.0 - margin - INSET_PX * f)).abs() < 1e-9, "{br:?}");
        assert!((br.y + br.h - (1117.0 - margin - INSET_PX * f)).abs() < 1e-9, "{br:?}");
        assert!((br.w - (ring - 2.0 * INSET_PX * f)).abs() < 1e-9, "{br:?}");
        assert!((br.radius - br.w / 2.0).abs() < 1e-9, "a circle stays a circle: {br:?}");

        let tl = preview_frame(&request("tl"), "source");
        assert!((tl.x - (margin + INSET_PX * f)).abs() < 1e-9, "{tl:?}");
        assert!((tl.y - (margin + INSET_PX * f)).abs() < 1e-9, "{tl:?}");
    }

    #[test]
    fn a_downscaled_recording_keeps_the_preview_the_same_share_of_the_screen() {
        let source = preview_frame(&request("br"), "source");
        let small = preview_frame(&request("br"), "720");
        // Sizes are rounded to even pixels at each resolution, so allow a couple of points.
        assert!((source.w - small.w).abs() < 3.0, "{source:?} vs {small:?}");
        assert!((source.x - small.x).abs() < 3.0, "{source:?} vs {small:?}");
    }
}
