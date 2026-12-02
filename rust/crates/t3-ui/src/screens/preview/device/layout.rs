//! Where the mirrored frame sits: `screenAspect`, `screenRotation` and `fitDeviceFrame` from
//! `DeviceStreamView.tsx` and `deviceFrameLayout.ts`.

use t3_client::device::{Orientation, ScreenConfig};
use t3_contracts::device::DevicePlatform;

/// Width over height of the displayed screen. Before the first screen report, a typical phone.
pub(super) fn screen_aspect(platform: &DevicePlatform, screen: Option<&ScreenConfig>) -> f64 {
    let Some(screen) = screen else {
        return if *platform == DevicePlatform::Ios {
            9. / 19.5
        } else {
            9. / 20.
        };
    };
    let (long, short) = (
        screen.width.max(screen.height),
        screen.width.min(screen.height),
    );
    if screen.orientation.landscape() {
        long / short
    } else {
        short / long
    }
}

/// serve-sim sends raw portrait framebuffers even when iOS reports landscape; the display is turned
/// by this many degrees.
pub(super) fn screen_rotation(platform: &DevicePlatform, screen: Option<&ScreenConfig>) -> i32 {
    let Some(screen) = screen else { return 0 };
    if *platform != DevicePlatform::Ios || screen.width > screen.height {
        return 0;
    }
    match screen.orientation {
        Orientation::LandscapeLeft => 90,
        Orientation::LandscapeRight => -90,
        Orientation::PortraitUpsideDown => 180,
        Orientation::Portrait => 0,
    }
}

/// The largest frame of `aspect` inside `width` × `height` after the controls rail's `right_inset`.
pub(super) fn fit_frame(aspect: f64, width: f64, height: f64, right_inset: f64) -> (f64, f64) {
    let available = (width - right_inset).max(0.);
    if available == 0. || height == 0. || !aspect.is_finite() || aspect <= 0. {
        return (0., 0.);
    }
    let by_height = (height * aspect, height);
    if by_height.0 <= available {
        by_height
    } else {
        (available, available / aspect)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn screen(width: f64, height: f64, orientation: Orientation) -> ScreenConfig {
        serde_json::from_value(serde_json::json!({
            "width": width, "height": height,
            "orientation": serde_json::to_value(orientation).expect("orientation"),
        }))
        .expect("screen")
    }

    #[test]
    fn aspect_is_the_displayed_shape_whatever_order_the_hub_reports() {
        let ios = DevicePlatform::Ios;
        assert_eq!(screen_aspect(&ios, None), 9. / 19.5);
        assert_eq!(screen_aspect(&DevicePlatform::Android, None), 9. / 20.);
        let portrait = screen(1170., 2532., Orientation::Portrait);
        assert_eq!(screen_aspect(&ios, Some(&portrait)), 1170. / 2532.);
        // A portrait framebuffer on a landscape device is displayed wide.
        let landscape = screen(1170., 2532., Orientation::LandscapeLeft);
        assert_eq!(screen_aspect(&ios, Some(&landscape)), 2532. / 1170.);
        let upside_down = screen(2532., 1170., Orientation::PortraitUpsideDown);
        assert_eq!(screen_aspect(&ios, Some(&upside_down)), 1170. / 2532.);
    }

    #[test]
    fn only_a_portrait_ios_framebuffer_is_turned() {
        let portrait_buffer = |orientation| screen(1170., 2532., orientation);
        let ios = DevicePlatform::Ios;
        assert_eq!(
            screen_rotation(&ios, Some(&portrait_buffer(Orientation::LandscapeLeft))),
            90
        );
        assert_eq!(
            screen_rotation(&ios, Some(&portrait_buffer(Orientation::LandscapeRight))),
            -90
        );
        assert_eq!(
            screen_rotation(
                &ios,
                Some(&portrait_buffer(Orientation::PortraitUpsideDown))
            ),
            180
        );
        assert_eq!(
            screen_rotation(&ios, Some(&portrait_buffer(Orientation::Portrait))),
            0
        );
        assert_eq!(
            screen_rotation(
                &ios,
                Some(&screen(2532., 1170., Orientation::LandscapeLeft))
            ),
            0
        );
        assert_eq!(
            screen_rotation(
                &DevicePlatform::Android,
                Some(&portrait_buffer(Orientation::LandscapeLeft))
            ),
            0
        );
        assert_eq!(screen_rotation(&ios, None), 0);
    }

    #[test]
    fn the_frame_fits_both_dimensions_and_leaves_room_for_the_rail() {
        assert_eq!(fit_frame(0.5, 400., 600., 0.), (300., 600.));
        assert_eq!(fit_frame(0.5, 200., 600., 0.), (200., 400.));
        assert_eq!(fit_frame(0.5, 300., 600., 56.), (244., 488.));
        assert_eq!(fit_frame(0.5, 40., 600., 56.), (0., 0.));
        assert_eq!(fit_frame(0.5, 400., 0., 0.), (0., 0.));
        assert_eq!(fit_frame(f64::NAN, 400., 600., 0.), (0., 0.));
    }
}
