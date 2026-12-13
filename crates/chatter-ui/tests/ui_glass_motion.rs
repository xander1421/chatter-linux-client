//! Anchored glass stays attached to the trigger when a transition reverses.
use i_slint_backend_testing::{TestingBackend, TestingBackendOptions, testing_backend};
use slint::ComponentHandle;

slint::slint! {
    import { PopupSurface } from "../../ui/components/popup_surface.slint";
    import { GlassDepth, GlassPress, GlassMotion } from "../../ui/components/glass_motion.slint";
    import { Appearance } from "../../ui/theme/appearance.slint";
    export component PopupMotion inherits Window {
        width: 400px;
        height: 640px;
        in property <bool> opened;
        in property <bool> above;
        out property <length> pivot-x: popup.transform-origin.x;
        out property <length> pivot-y: popup.transform-origin.y;
        out property <float> zoom: popup.transform-scale-y;
        out property <float> breadth: popup.transform-scale-x;
        out property <length> corner: popup.border-radius;
        out property <length> cast-radius: popup.shadow-radius;
        out property <float> lens: popup.curvature;
        out property <float> depth-scale: depth.scale;
        out property <float> press-scale: press.scale-y;
        out property <float> first: GlassMotion.reveal(popup.open-progress, 0);
        out property <float> last: GlassMotion.reveal(popup.open-progress, 2);
        depth := GlassDepth { covered: root.opened; }
        press := GlassPress { pressed: root.opened; }
        callback reduce();
        reduce => { Appearance.prefer-reduce-motion = true; }
        popup := PopupSurface {
            width: 300px;
            height: 240px;
            pivot-x: 350px;
            transform-origin: { x: self.anchor-x, y: self.anchor-y };
            transform-scale-x: self.zoom-x;
            transform-scale-y: self.zoom-y;
            shown: root.opened;
            enter-distance: root.above ? -8px : 8px;
            Rectangle { background: #fff; }
        }
    }
}

fn advance(ms: u64) {
    slint::platform::update_timers_and_animations();
    testing_backend::mock_elapsed_time(ms);
    slint::platform::update_timers_and_animations();
}

#[test]
fn popup_reverses_at_current_scale_and_honors_reduced_motion() {
    slint::platform::set_platform(Box::new(TestingBackend::new(TestingBackendOptions {
        mock_time: true,
        threading: false,
        renderer_name: Some("software".into()),
    })))
    .unwrap();
    let popup = PopupMotion::new().unwrap();
    popup.show().unwrap();
    advance(300);
    assert_eq!((popup.get_pivot_x(), popup.get_pivot_y()), (300., 0.));
    popup.set_above(true);
    assert_eq!(popup.get_pivot_y(), 240.);
    let closed = popup.get_zoom();
    let seed = popup.get_corner();
    assert_eq!(popup.get_cast_radius(), seed);
    assert_eq!(popup.get_depth_scale(), 1.);
    assert_eq!(popup.get_lens(), 0.);
    popup.set_opened(true);
    for _ in 0..6 {
        advance(10);
        assert_eq!(popup.get_cast_radius(), popup.get_corner().round());
    }
    let opening = popup.get_zoom();
    assert!(closed < opening && opening < 1.);
    assert!(popup.get_breadth() > opening);
    assert!(popup.get_lens() > 0. && popup.get_corner() < seed);
    assert!(popup.get_depth_scale() < 1. && popup.get_press_scale() < 1.);
    popup.set_opened(false);
    advance(36);
    let closing = popup.get_zoom();
    assert!(closed < closing && closing < opening);
    assert!(
        closing - closed > (opening - closed) * 0.75,
        "abrupt first exit frames"
    );
    popup.set_opened(true);
    advance(0);
    assert!((popup.get_zoom() - closing).abs() < 0.001);
    advance(80);
    assert!(
        popup.get_first() > popup.get_last(),
        "rows must arrive from the source"
    );
    advance(126);
    assert!(
        popup.get_zoom() > 1.,
        "the trailing edge must rebound past rest"
    );
    advance(200);
    assert_eq!(popup.get_zoom(), 1.);
    assert_eq!(popup.get_lens(), 0.);
    assert_eq!(popup.get_last(), 1.);
    assert_eq!(popup.get_cast_radius(), popup.get_corner());
    assert!((popup.get_depth_scale() - 0.945).abs() < 0.001);
    popup.invoke_reduce();
    popup.set_opened(false);
    advance(1);
    assert_eq!(popup.get_zoom(), closed);
    popup.set_opened(true);
    advance(1);
    assert_eq!(popup.get_zoom(), 1.);
    assert_eq!(popup.get_depth_scale(), 1.);
    assert_eq!(popup.get_press_scale(), 1.);
}
