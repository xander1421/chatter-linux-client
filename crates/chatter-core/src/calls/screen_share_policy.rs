//! Pure screen-share link policy, independent of the SDK and capture platform.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Target {
    pub(crate) bitrate: u64,
    pub(crate) fps: f64,
    pub(crate) scale: f64,
}

pub(crate) struct Controller {
    native_budget: u64,
    native_fps: u32,
    budget: u64,
    healthy: u32,
    congested: u32,
    android: bool,
}

impl Controller {
    #[cfg(any(not(target_os = "android"), test))]
    pub(crate) fn new(width: u32, height: u32, fps: u32, metered: bool) -> Self {
        let native_budget = (width as u64 * height as u64 * 16).clamp(10_000_000, 150_000_000);
        Self {
            native_budget,
            native_fps: fps.max(1),
            budget: if metered { 2_000_000 } else { native_budget },
            healthy: 0,
            congested: 0,
            android: false,
        }
    }

    /// Mobile H.264 screen sharing needs far less bitrate than desktop NVENC's
    /// 16 bpp lossless ceiling. Using the 27 Mbps desktop budget as the scale
    /// denominator trapped 880x1920 Android shares at 4x downscale (220x480)
    /// whenever link BWE was below ~8.5 Mbps, starving WebRTC BWE probing at
    /// ~80 Kbps indefinitely. Cap Android screen-share capture/encode at 30 fps
    /// to match `HardwareVideoEncoder.MAX_VIDEO_FRAMERATE`, double bits per
    /// frame during scrolls, and stay well inside older mobile OMX H.264
    /// hardware decoders so non-droppable P-frames never build multi-second
    /// receive queues.
    #[cfg(any(target_os = "android", test))]
    pub(crate) fn new_android(width: u32, height: u32, fps: u32, metered: bool) -> Self {
        let native_budget = Self::android_max_bitrate(width, height, false);
        Self {
            native_budget,
            native_fps: fps.clamp(1, 30),
            budget: if metered { 2_000_000 } else { native_budget },
            healthy: 0,
            congested: 0,
            android: true,
        }
    }

    #[cfg(any(target_os = "android", test))]
    pub(crate) fn android_max_bitrate(width: u32, height: u32, metered: bool) -> u64 {
        if metered {
            4_000_000
        } else {
            (width as u64 * height as u64 * 4).clamp(4_000_000, 8_000_000)
        }
    }

    fn ceiling(&self, metered: bool) -> u64 {
        if self.android {
            if metered {
                self.native_budget.min(4_000_000)
            } else {
                self.native_budget
            }
        } else if metered {
            self.native_budget.min(6_000_000)
        } else {
            self.native_budget
        }
    }

    pub(crate) fn target(&self, metered: bool) -> Target {
        // Preserve motion first. The native budget is a quality ceiling, not
        // the bandwidth required for a smooth stream. Spending a smaller
        // budget entirely on native-resolution frames turned ordinary links
        // into 15fps shares. Scale pixels before reducing frame cadence.
        let base_scale: f64 = if metered { 1.5 } else { 1.0 };
        let budget = self.budget.min(self.ceiling(metered));
        let ratio = budget as f64 / self.native_budget as f64;
        let floor_fps = self.native_fps.min(15) as f64;
        let scale = (1.0 / ratio.sqrt()).clamp(base_scale, 4.0);
        let fps = (self.native_fps as f64 * budget as f64 / self.native_budget as f64
            * scale.powi(2))
        .clamp(floor_fps, self.native_fps as f64);
        Target {
            bitrate: budget,
            fps,
            scale,
        }
    }

    pub(crate) fn observe(
        &mut self,
        available: Option<u64>,
        bandwidth_limited: bool,
        metered: bool,
    ) -> Target {
        self.budget = self.budget.min(self.ceiling(metered));
        // Reserve room for audio, retransmissions and BWE estimation error.
        let desired =
            available.map(|bps| (bps.saturating_mul(4) / 5).clamp(150_000, self.ceiling(metered)));
        if let Some(desired) = desired.filter(|bps| *bps < self.budget) {
            if self.android {
                // Smooth Android downward steps with 2-tick hysteresis so a
                // single transient Wi-Fi dip or cold-start BWE sample does not
                // force a MediaCodec resolution restart + keyframe stall.
                self.congested += 1;
                if self.congested >= 2 || desired <= self.budget / 2 {
                    let floor = (self.budget * 2 / 3).max(desired);
                    self.budget = floor.max(150_000);
                    self.congested = 0;
                }
            } else {
                self.budget = desired;
            }
            self.healthy = 0;
        } else if bandwidth_limited && available.is_none() {
            // A sender bandwidth signal is useful even if candidate-pair BWE
            // is absent. Never ramp on missing/stale telemetry alone.
            self.budget = (self.budget * 4 / 5).max(150_000);
            self.healthy = 0;
            self.congested = 0;
        } else if let Some(desired) = desired {
            // The sender may still report bandwidth limitation while BWE has
            // headroom above our reduced cap. Blocking recovery on that flag
            // traps a share at its low target after a transient slowdown.
            self.congested = 0;
            self.healthy += 1;
            if self.healthy >= 3 {
                self.budget = (self.budget + (self.budget / 5).max(100_000)).min(desired);
                self.healthy = 0;
            }
        } else {
            self.healthy = 0;
            self.congested = 0;
        }
        #[cfg(target_os = "android")]
        if self.android {
            return self.android_target(metered);
        }
        self.target(metered)
    }

    /// MediaCodec rejects odd encoder sizes produced by arbitrary RTP scales.
    /// Android capture dimensions are multiples of eight; exact 1x/2x/4x
    /// divisors preserve even sizes while keeping UI text crisp at native
    /// resolution down to ~1.2 Mbps unmetered (1.8 Mbps metered), dropping to
    /// 2x below that and 4x only under severe (<400 kbps) congestion.
    #[cfg(any(target_os = "android", test))]
    pub(crate) fn android_target(&self, metered: bool) -> Target {
        let budget = self.budget.min(self.ceiling(metered));
        let floor_fps = self.native_fps.min(15) as f64;
        let max_fps = self.native_fps.min(30) as f64;
        let full_res_min = if metered { 1_800_000u64 } else { 1_200_000u64 };
        let half_res_min = 400_000u64;
        let (scale, fps) = if budget >= full_res_min {
            let base_fps = 20.0_f64.min(max_fps);
            let span = (2_500_000u64.saturating_sub(full_res_min)).max(1) as f64;
            let frac = (budget.saturating_sub(full_res_min) as f64 / span).clamp(0.0, 1.0);
            (
                1.0,
                (base_fps + frac * (max_fps - base_fps)).clamp(floor_fps, max_fps),
            )
        } else if budget >= half_res_min {
            let cap_fps = max_fps;
            let base_fps = 15.0_f64.min(cap_fps);
            let span = (full_res_min - half_res_min).max(1) as f64;
            let frac = (budget.saturating_sub(half_res_min) as f64 / span).clamp(0.0, 1.0);
            (
                2.0,
                (base_fps + frac * (cap_fps - base_fps)).clamp(floor_fps, cap_fps),
            )
        } else {
            let cap_fps = max_fps.min(24.0);
            let span = (half_res_min - 150_000).max(1) as f64;
            let frac = (budget.saturating_sub(150_000) as f64 / span).clamp(0.0, 1.0);
            (
                4.0,
                (floor_fps + frac * (cap_fps - floor_fps)).clamp(floor_fps, cap_fps),
            )
        };
        Target {
            bitrate: budget,
            fps: fps.round(),
            scale,
        }
    }

    /// Suppress no-op `RtpSender::set_parameters` / `CCodecConfig` thrashing
    /// when scale is unchanged and bitrate/fps moved within a small deadband.
    pub(crate) fn should_apply(applied: Option<Target>, next: Target) -> bool {
        let Some(prev) = applied else {
            return true;
        };
        if prev.scale != next.scale {
            return true;
        }
        if (prev.fps - next.fps).abs() >= 3.0 {
            return true;
        }
        prev.bitrate.abs_diff(next.bitrate).saturating_mul(100) >= prev.bitrate.saturating_mul(15)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn android_scales_keep_hardware_encoder_dimensions_even() {
        // S9's 932x1920 probe becomes 928x1920 at capture allocation.
        // Include landscape and S25-like portrait dimensions as well.
        for (width, height) in [(928, 1920), (1920, 928), (880, 1920), (1080, 1920)] {
            let mut c = Controller::new_android(width, height, 60, false);
            for metered in [false, true] {
                for bps in (150_000..40_000_000).step_by(97_003) {
                    c.observe(Some(bps), false, metered);
                    let target = c.android_target(metered);
                    assert!([1.0, 2.0, 4.0].contains(&target.scale));
                    assert_eq!((width as f64 / target.scale) % 2.0, 0.0);
                    assert_eq!((height as f64 / target.scale) % 2.0, 0.0);
                    assert!(target.fps >= 15.0 && target.fps <= 30.0);
                }
            }
        }
    }

    #[test]
    fn android_keeps_native_resolution_on_ordinary_wifi_and_only_uses_4x_under_severe_congestion() {
        let mut c = Controller::new_android(880, 1920, 60, false);
        // Typical 2.5 Mbps BWE -> desired = 2.0 Mbps: MUST stay at native 1.0x (880x1920), NOT 4x (220x480).
        for _ in 0..8 {
            c.observe(Some(2_500_000), false, false);
        }
        let wifi = c.android_target(false);
        assert_eq!(
            wifi.scale, 1.0,
            "expected crisp native resolution at 2 Mbps: {wifi:?}"
        );
        assert!(wifi.fps >= 24.0 && wifi.fps <= 30.0, "{wifi:?}");

        // Constrained 1.0 Mbps BWE -> desired = 800 kbps: 2x (440x960), still readable.
        for _ in 0..12 {
            c.observe(Some(1_000_000), true, false);
        }
        let mid = c.android_target(false);
        assert_eq!(mid.scale, 2.0, "expected 2x at 800 kbps: {mid:?}");

        // Severe 300 kbps BWE -> desired = 240 kbps: 4x emergency fallback.
        for _ in 0..12 {
            c.observe(Some(300_000), true, false);
        }
        let severe = c.android_target(false);
        assert_eq!(
            severe.scale, 4.0,
            "expected 4x only under severe congestion: {severe:?}"
        );

        // Recovers back to native 1.0x once Wi-Fi headroom returns.
        for _ in 0..60 {
            c.observe(Some(5_000_000), false, false);
        }
        let recovered = c.android_target(false);
        assert_eq!(
            recovered.scale, 1.0,
            "must recover back to 1.0x: {recovered:?}"
        );
    }

    #[test]
    fn should_apply_deadband_avoids_minor_bitrate_thrash() {
        let base = Target {
            bitrate: 2_000_000,
            fps: 40.0,
            scale: 1.0,
        };
        assert!(Controller::should_apply(None, base));
        // 8% bitrate jitter with same scale/fps should not trigger SetParameters.
        assert!(!Controller::should_apply(
            Some(base),
            Target {
                bitrate: 1_850_000,
                fps: 39.0,
                scale: 1.0,
            }
        ));
        // >=15% bitrate shift, >=3 fps shift, or scale change applies immediately.
        assert!(Controller::should_apply(
            Some(base),
            Target {
                bitrate: 1_650_000,
                fps: 40.0,
                scale: 1.0,
            }
        ));
        assert!(Controller::should_apply(
            Some(base),
            Target {
                bitrate: 2_000_000,
                fps: 44.0,
                scale: 1.0,
            }
        ));
        assert!(Controller::should_apply(
            Some(base),
            Target {
                bitrate: 2_000_000,
                fps: 40.0,
                scale: 2.0,
            }
        ));
    }

    #[test]
    fn preserves_motion_before_resolution_and_recovers_with_hysteresis() {
        let mut c = Controller::new(1920, 1080, 60, false);
        let t = c.observe(Some(c.native_budget / 2), false, false);
        assert!((t.fps - 60.0).abs() < 0.001);
        assert!(t.scale > 1.0);
        let low = c.observe(Some(500_000), true, false);
        assert_eq!(low.fps, 15.0);
        assert!(low.scale > 1.0);
        let budget = c.budget;
        for _ in 0..2 {
            c.observe(Some(100_000_000), false, false);
        }
        assert_eq!(c.budget, budget);
        c.observe(Some(100_000_000), false, false);
        assert!(c.budget > budget);
    }

    #[test]
    fn ordinary_desktop_and_mobile_links_keep_smooth_motion() {
        for (width, height, metered) in [(1920, 1080, false), (1080, 1920, true)] {
            let mut c = Controller::new(width, height, 60, metered);
            let t = c.observe(Some(3_000_000), true, metered);
            assert!(t.fps >= 55.0 && t.fps <= 60.0, "{t:?}");
            assert!(t.scale > 1.0 && t.scale <= 4.0);
            assert!(t.bitrate <= 2_400_000);
        }
    }

    #[test]
    fn bandwidth_flag_does_not_block_recovery_with_measured_headroom() {
        let mut c = Controller::new(1920, 1080, 60, false);
        c.observe(Some(500_000), true, false);
        let low = c.budget;
        for _ in 0..2 {
            c.observe(Some(10_000_000), true, false);
            assert_eq!(c.budget, low);
        }
        c.observe(Some(10_000_000), true, false);
        assert!(c.budget > low);
        for _ in 0..90 {
            c.observe(Some(10_000_000), true, false);
        }
        assert_eq!(c.budget, 8_000_000);
    }

    #[test]
    fn severely_limited_links_and_low_fps_sources_remain_bounded() {
        for fps in [1, 10, 30, 60, 144] {
            let mut c = Controller::new(5120, 1440, fps, false);
            let t = c.observe(Some(1), true, false);
            assert_eq!(t.bitrate, 150_000);
            assert!((1.0..=4.0).contains(&t.scale));
            assert!(t.fps >= fps.min(15) as f64 && t.fps <= fps as f64);
        }
    }

    #[test]
    fn metered_budget_is_bounded_even_after_network_switch() {
        let mut c = Controller::new(1920, 1080, 60, true);
        assert_eq!(c.budget, 2_000_000);
        for _ in 0..60 {
            c.observe(Some(200_000_000), false, true);
        }
        assert_eq!(c.budget, 6_000_000);
        assert!(c.target(true).scale >= 1.5);
        for _ in 0..60 {
            c.observe(Some(200_000_000), false, false);
        }
        assert!(c.budget > 6_000_000);
        c.observe(None, false, true);
        assert!(c.budget <= 6_000_000);
    }
    #[test]
    fn missing_telemetry_never_ramps_and_desktop_recovers_native_quality() {
        let mut c = Controller::new(5120, 1440, 144, false);
        let original = c.target(false);
        assert_eq!(original.fps, 144.0);
        assert_eq!(original.scale, 1.0);
        c.observe(None, true, false);
        let budget = c.budget;
        for _ in 0..10 {
            c.observe(None, false, false);
        }
        assert_eq!(c.budget, budget);
        for _ in 0..15 {
            c.observe(Some(200_000_000), false, false);
        }
        assert_eq!(c.target(false), original);
    }
}
