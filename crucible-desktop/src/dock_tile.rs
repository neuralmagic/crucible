//! A progress bar drawn over the app's Dock icon. Call it on the main thread. Off macOS it does
//! nothing.

#[cfg_attr(not(target_os = "macos"), allow(unused_variables))]
pub fn set_progress(fraction: Option<f64>) {
    #[cfg(target_os = "macos")]
    mac::set_progress(fraction.map(clamp));
}

#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn clamp(fraction: f64) -> f64 {
    if fraction.is_nan() {
        0.0
    } else {
        fraction.clamp(0.0, 1.0)
    }
}

#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn bar(side: f64, fraction: f64) -> ([f64; 4], [f64; 4]) {
    let inset = side * 0.12;
    let height = side * 0.1;
    let y = side * 0.08;
    let width = side - 2.0 * inset;
    (
        [inset, y, width, height],
        [inset, y, width * clamp(fraction), height],
    )
}

#[cfg(target_os = "macos")]
mod mac {
    use objc2::runtime::AnyObject;
    use objc2::{class, msg_send};
    use objc2_foundation::{NSPoint, NSRect, NSSize};

    const SOURCE_OVER: usize = 2;

    fn rect([x, y, w, h]: [f64; 4]) -> NSRect {
        NSRect::new(NSPoint::new(x, y), NSSize::new(w, h))
    }

    unsafe fn fill(color: *mut AnyObject, bounds: [f64; 4]) {
        let radius = bounds[3] / 2.0;
        unsafe {
            let _: () = msg_send![color, setFill];
            let path: *mut AnyObject = msg_send![
                class!(NSBezierPath),
                bezierPathWithRoundedRect: rect(bounds),
                xRadius: radius,
                yRadius: radius
            ];
            let _: () = msg_send![path, fill];
        }
    }

    pub(super) fn set_progress(fraction: Option<f64>) {
        objc2::rc::autoreleasepool(|_| unsafe {
            let app: *mut AnyObject = msg_send![class!(NSApplication), sharedApplication];
            let tile: *mut AnyObject = msg_send![app, dockTile];
            let Some(fraction) = fraction else {
                let _: () = msg_send![tile, setContentView: std::ptr::null_mut::<AnyObject>()];
                let _: () = msg_send![tile, display];
                return;
            };
            let icon: *mut AnyObject = msg_send![app, applicationIconImage];
            let side = 128.0;
            let image: *mut AnyObject = msg_send![class!(NSImage), alloc];
            let image: *mut AnyObject = msg_send![image, initWithSize: NSSize::new(side, side)];
            let _: () = msg_send![image, lockFocus];
            let _: () = msg_send![
                icon,
                drawInRect: rect([0.0, 0.0, side, side]),
                fromRect: rect([0.0; 4]),
                operation: SOURCE_OVER,
                fraction: 1.0f64
            ];
            let (track, done) = super::bar(side, fraction);
            fill(
                msg_send![class!(NSColor), colorWithWhite: 0.0f64, alpha: 0.55f64],
                track,
            );
            fill(msg_send![class!(NSColor), systemBlueColor], done);
            let _: () = msg_send![image, unlockFocus];
            let view: *mut AnyObject = msg_send![class!(NSImageView), imageViewWithImage: image];
            let _: () = msg_send![image, release];
            let _: () = msg_send![tile, setContentView: view];
            let _: () = msg_send![tile, display];
        });
    }
}

#[cfg(test)]
mod tests {
    use crate::dock_tile::{bar, clamp};

    #[test]
    fn the_bar_fills_its_track_by_the_fraction_and_never_past_it() {
        let (track, done) = bar(100.0, 0.5);
        assert_eq!(track, [12.0, 8.0, 76.0, 10.0]);
        assert_eq!(done, [12.0, 8.0, 38.0, 10.0]);
        assert_eq!(bar(100.0, 3.0).1[2], 76.0);
        assert_eq!(bar(100.0, -1.0).1[2], 0.0);
        assert_eq!(clamp(f64::NAN), 0.0);
    }
}
