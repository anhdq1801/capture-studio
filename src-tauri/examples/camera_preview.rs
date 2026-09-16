//! Open the camera preview window for a few seconds straight from the terminal, to check the
//! AVFoundation path without building and installing the app.
//!
//!   cargo run --example camera_preview -- "FaceTime HD Camera"
//!
//! Run from a terminal, camera access is asked for (and remembered) on behalf of the terminal
//! app, not Capture Studio.

#[cfg(target_os = "macos")]
fn main() {
    use capture_studio_lib::camera_preview::{
        camera_suspended, ensure_access, hide_on_main, is_running, show_on_main, PreviewFrame,
    };
    use objc2::MainThreadMarker;
    use objc2_app_kit::NSApplication;
    use objc2_foundation::{NSDate, NSRunLoop};

    let device = std::env::args().nth(1).unwrap_or_else(|| "FaceTime HD Camera".into());
    let mtm = MainThreadMarker::new().expect("examples start on the main thread");
    let _app = NSApplication::sharedApplication(mtm);
    let spin = |secs: f64| {
        NSRunLoop::currentRunLoop().runUntilDate(&NSDate::dateWithTimeIntervalSinceNow(secs))
    };

    ensure_access().expect("camera access");
    let suspended = camera_suspended(&device);
    println!("camera suspended: {suspended:?}");
    if suspended == Some(true) {
        // The app refuses here too: a suspended camera never delivers a frame.
        println!("not opening a preview of a camera that is switched off");
        return;
    }
    let frame = PreviewFrame { x: 60.0, y: 120.0, w: 220.0, h: 220.0, radius: 110.0, border: 4.0 };
    show_on_main(mtm, &device, frame).expect("the preview opens");
    spin(3.0);
    println!("camera running after 3 s: {:?}", is_running());

    // Moving an open preview must not reopen the camera.
    show_on_main(mtm, &device, PreviewFrame { x: 300.0, ..frame }).expect("the preview moves");
    spin(0.5);
    println!("still running after a move: {:?}", is_running());

    hide_on_main();
    spin(0.5);
    println!("after closing, a preview is open: {}", is_running().is_some());
}

#[cfg(not(target_os = "macos"))]
fn main() {
    eprintln!("The camera preview exists on macOS only.");
}
