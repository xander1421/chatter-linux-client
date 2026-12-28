// Copyright © SixtyFPS GmbH <info@slint.dev>
// SPDX-License-Identifier: GPL-3.0-only OR LicenseRef-Slint-Royalty-free-2.0 OR LicenseRef-Slint-Software-3.0

// cSpell: ignore rrect skpath

use std::pin::Pin;

use super::{PhysicalBorderRadius, PhysicalLength, PhysicalPoint, PhysicalRect, PhysicalSize};
use i_slint_core::graphics::ApproxEq;
use i_slint_core::graphics::ResolvedBrush;
use i_slint_core::graphics::boxshadowcache::BoxShadowCache;
use i_slint_core::graphics::euclid::num::Zero;
use i_slint_core::graphics::euclid::{self, Vector2D};
use i_slint_core::item_rendering::{
    BorderRectLayout, CachedRenderingData, ItemCache, ItemRenderer, ItemRendererFeatures,
    LayerRenderer, RenderImage, RenderText,
};
use i_slint_core::items::{
    Backdrop, ImageFit, ImageRendering, ItemRc, Layer, Opacity, RenderingResult,
};
use i_slint_core::lengths::{
    LogicalBorderRadius, LogicalLength, LogicalPoint, LogicalPx, LogicalRect, LogicalSize,
    LogicalVector, PhysicalPx, RectLengths, ScaleFactor, SizeLengths, logical_size_from_api,
};
use i_slint_core::textlayout::sharedparley::{self, GlyphRenderer, fontique};
use i_slint_core::window::WindowInner;
use i_slint_core::{Brush, Color, SharedString};
use skia_safe::{Matrix, QuickReject, TileMode};

pub type SkiaBoxShadowCache = BoxShadowCache<skia_safe::Image>;

#[derive(Clone, Copy)]
struct RenderState {
    #[cfg(feature = "painted-scroll-probe")]
    painted_mask: u64,
    #[cfg(feature = "painted-scroll-probe")]
    painted_blocked: bool,
    alpha: f32,
    transform: i_slint_core::lengths::ItemTransform,
}

pub struct SkiaItemRenderer<'a> {
    #[cfg(feature = "painted-scroll-probe")]
    pub(crate) painted_main_target: bool,
    #[cfg(feature = "painted-scroll-probe")]
    painted_frame: Option<(u64,u64)>,
    pub canvas: &'a skia_safe::Canvas,
    pub scale_factor: ScaleFactor,
    pub window: &'a i_slint_core::api::Window,
    surface: Option<&'a dyn crate::Surface>,
    state_stack: Vec<RenderState>,
    current_state: RenderState,
    image_cache: &'a ItemCache<Option<skia_safe::Image>>,
    layer_cache: &'a ItemCache<Option<(PhysicalPoint, skia_safe::Image)>>,
    path_cache: &'a ItemCache<Option<(Vector2D<f32, PhysicalPx>, skia_safe::Path)>>,
    text_layout_cache: &'a sharedparley::TextLayoutCache,
    box_shadow_cache: &'a SkiaBoxShadowCache,
}

impl<'a> SkiaItemRenderer<'a> {
    pub fn new(
        canvas: &'a skia_safe::Canvas,
        window: &'a i_slint_core::api::Window,
        surface: Option<&'a dyn crate::Surface>,
        image_cache: &'a ItemCache<Option<skia_safe::Image>>,
        layer_cache: &'a ItemCache<Option<(PhysicalPoint, skia_safe::Image)>>,
        path_cache: &'a ItemCache<Option<(Vector2D<f32, PhysicalPx>, skia_safe::Path)>>,
        text_layout_cache: &'a sharedparley::TextLayoutCache,
        box_shadow_cache: &'a SkiaBoxShadowCache,
    ) -> Self {
        Self {
            #[cfg(feature = "painted-scroll-probe")]
            painted_main_target: false,
            #[cfg(feature = "painted-scroll-probe")]
            painted_frame: i_slint_core::painted_scroll_probe::frame_token(),
            canvas,
            scale_factor: ScaleFactor::new(window.scale_factor()),
            window,
            surface,
            state_stack: Vec::new(),
            current_state: RenderState {
                #[cfg(feature = "painted-scroll-probe")]
                painted_mask: 0,
                #[cfg(feature = "painted-scroll-probe")]
                painted_blocked: false,
                alpha: 1.0,
                transform: i_slint_core::lengths::ItemTransform::identity(),
            },
            image_cache,
            layer_cache,
            path_cache,
            text_layout_cache,
            box_shadow_cache,
        }
    }

    #[cfg(feature = "painted-scroll-probe")]
    fn painted_geometry(&self) -> i_slint_core::painted_scroll_probe::Geometry {
        let mut canvas = [0.; 9];
        self.canvas.local_to_device_as_3x3().get_9(&mut canvas);
        let t = self.current_state.transform;
        i_slint_core::painted_scroll_probe::Geometry {
            canvas, logical: [t.m11, t.m12, t.m21, t.m22, t.m31, t.m32],
        }
    }
    #[cfg(feature = "painted-scroll-probe")]
    fn painted_reject_scope(&mut self, reason: i_slint_core::painted_scroll_probe::Reason) {
        if !i_slint_core::painted_scroll_probe::frame_matches(self.painted_frame) || !self.painted_main_target { return; }
        if self.current_state.painted_mask != 0 { i_slint_core::painted_scroll_probe::note(reason); }
        i_slint_core::painted_scroll_probe::reject_unwitnessed(self.current_state.painted_mask);
        self.current_state.painted_blocked = true;
    }
    #[cfg(feature = "painted-scroll-probe")]
    fn painted_witness(&self, item: &ItemRc, rect: skia_safe::Rect, paint: &skia_safe::Paint, kind: u8) {
        if !i_slint_core::painted_scroll_probe::frame_matches(self.painted_frame) || !self.painted_main_target
            || self.current_state.painted_mask == 0 { return; }
        let geometry = self.painted_geometry();
        let clip = self.canvas.device_clip_bounds();
        // local_clip_bounds() is outset by one pixel and is not containment
        // evidence. Device bounds are integer outer bounds; require their
        // one-pixel interior, conservatively excluding fractional/AA edges.
        // Core independently requires the matrix to be finite/unit/translation.
        let dx = f64::from(geometry.canvas[2]);
        let dy = f64::from(geometry.canvas[5]);
        let eligible = !self.current_state.painted_blocked && self.current_state.alpha == 1.
            && paint.alpha_f() > 0. && self.canvas.is_clip_rect()
            && rect.width() > 0. && rect.height() > 0.
            && [rect.left, rect.top, rect.right, rect.bottom].iter().all(|n| n.is_finite())
            && clip.is_some_and(|c| f64::from(rect.left) + dx >= f64::from(c.left) + 1.
                && f64::from(rect.top) + dy >= f64::from(c.top) + 1.
                && f64::from(rect.right) + dx <= f64::from(c.right) - 1.
                && f64::from(rect.bottom) + dy <= f64::from(c.bottom) - 1.);
        let root = ItemRc::new(item.item_tree().clone(), 0).downgrade();
        i_slint_core::painted_scroll_probe::witness(&root, item.index(), self.current_state.painted_mask,
            geometry, self.scale_factor.get(), kind, eligible);
    }

    fn default_paint(&self) -> Option<skia_safe::Paint> {
        if self.current_state.alpha.approx_eq(&1.0) {
            None
        } else {
            let mut paint = skia_safe::Paint::default();
            paint.set_alpha_f(self.current_state.alpha);
            Some(paint)
        }
    }

    /// Skia leaves anti-aliasing off by default, which keeps an upright rectangle's edges crisp.
    /// A transform that tilts the rectangle turns those edges into stair steps instead.
    fn needs_anti_alias(&self) -> bool {
        !self
            .canvas
            .local_to_device_as_3x3()
            .preserves_axis_alignment()
    }

    fn drop_shadow_downscale(blur: f32) -> f32 {
        // Large Gaussian blurs remove all high-frequency detail, so rendering
        // the shadow into a reduced-resolution surface and linearly upsampling
        // is visually indistinguishable while cutting FBO bytes/fill up to 16x.
        if blur >= 16.0 {
            0.25
        } else if blur >= 8.0 {
            0.5
        } else {
            1.0
        }
    }

    fn render_drop_shadow_image(
        canvas: &skia_safe::Canvas,
        shadow_options: &i_slint_core::graphics::boxshadowcache::BoxShadowOptions,
    ) -> Option<skia_safe::Image> {
        #[cfg(target_os = "android")]
        let _trace = crate::renderer_trace::Section::new(c"Chatter Skia shadow construct drop");
        let shape_size = shadow_options.shape_size();
        if shape_size.is_empty() {
            return None;
        }

        let tex_size = shadow_options.drop_texture_size();
        let scale = Self::drop_shadow_downscale(shadow_options.blur.get());
        let canvas_size = skia_safe::Size::new(
            (tex_size.width * scale).max(1.0),
            (tex_size.height * scale).max(1.0),
        );

        let image_info = crate::image_info(
            canvas_size.to_ceil(),
            skia_safe::ColorType::RGBA8888,
            skia_safe::AlphaType::Premul,
        );

        let rounded_rect = to_skia_rrect(
            &PhysicalRect::new(shadow_options.shape_origin(), shape_size),
            &shadow_options.outer_radius(),
        );

        let mut paint = crate::solid_paint(&shadow_options.color);
        paint.set_anti_alias(true);
        if shadow_options.blur.get() > 0. {
            paint.set_mask_filter(skia_safe::MaskFilter::blur(
                skia_safe::BlurStyle::Normal,
                shadow_options.blur_sigma(),
                None,
            ));
        }

        let mut surface = canvas.new_surface(&image_info, None)?;
        let surface_canvas = surface.canvas();
        surface_canvas.clear(skia_safe::Color::TRANSPARENT);
        if scale < 1.0 {
            surface_canvas.scale((scale, scale));
        }
        surface_canvas.draw_rrect(rounded_rect, &paint);
        Some(surface.image_snapshot())
    }

    fn render_inset_shadow_image(
        canvas: &skia_safe::Canvas,
        shadow_options: &i_slint_core::graphics::boxshadowcache::BoxShadowOptions,
    ) -> Option<skia_safe::Image> {
        #[cfg(target_os = "android")]
        let _trace = crate::renderer_trace::Section::new(c"Chatter Skia shadow construct inset");
        let width = shadow_options.width.get();
        let height = shadow_options.height.get();
        if width < 1. || height < 1. {
            return None;
        }
        let blur = shadow_options.blur.get();
        let spread = shadow_options.spread.get();
        let radius = shadow_options.radius;
        let offset_x = shadow_options.offset_x_inset;
        let offset_y = shadow_options.offset_y_inset;

        // Image is sized to the rectangle's geometry; the geometry rrect serves as the clip so the
        // outer blurred edge stays hidden.
        let canvas_size = skia_safe::ISize::new(width.ceil() as i32, height.ceil() as i32);
        let image_info = crate::image_info(
            canvas_size,
            skia_safe::ColorType::RGBA8888,
            skia_safe::AlphaType::Premul,
        );

        let geometry_rrect = to_skia_rrect(
            &PhysicalRect::new(PhysicalPoint::zero(), PhysicalSize::new(width, height)),
            &radius,
        );

        // Inner "hole" rrect: geometry inset by spread on each side, translated by offset.
        let inner_rect = skia_safe::Rect::new(
            spread + offset_x,
            spread + offset_y,
            width - spread + offset_x,
            height - spread + offset_y,
        );
        let inner_radius = shadow_options.inner_radius();
        let inner_rrect = to_skia_rrect(
            &PhysicalRect::new(
                PhysicalPoint::new(inner_rect.left, inner_rect.top),
                PhysicalSize::new(inner_rect.width(), inner_rect.height()),
            ),
            &inner_radius,
        );

        // Outer rect inflated well beyond the geometry so its blurred edge falls outside the clip.
        let inflate = blur + spread.abs() + offset_x.abs() + offset_y.abs() + 16.;
        let outer_rect =
            skia_safe::Rect::new(-inflate, -inflate, width + inflate, height + inflate);

        let mut path_builder = skia_safe::PathBuilder::new();
        path_builder.set_fill_type(skia_safe::PathFillType::EvenOdd);
        path_builder.add_rect(outer_rect, None, None);
        path_builder.add_rrect(inner_rrect, None, None);
        let path = path_builder.detach();

        let mut paint = crate::solid_paint(&shadow_options.color);
        paint.set_anti_alias(true);
        if blur > 0. {
            paint.set_mask_filter(skia_safe::MaskFilter::blur(
                skia_safe::BlurStyle::Normal,
                shadow_options.blur_sigma(),
                None,
            ));
        }

        let mut surface = canvas.new_surface(&image_info, None)?;
        let surface_canvas = surface.canvas();
        surface_canvas.clear(skia_safe::Color::TRANSPARENT);
        surface_canvas.clip_rrect(geometry_rrect, None, true);
        surface_canvas.draw_path(&path, &paint);
        Some(surface.image_snapshot())
    }

    fn solid_color_paint(&self, color: &i_slint_core::Color) -> Option<skia_safe::Paint> {
        let alpha = color.alpha() as f32 * (1.0 / 255.0) * self.current_state.alpha;
        if alpha <= 0.0 {
            return None;
        }
        let mut c4 = to_skia_color4f(color);
        c4.a = alpha;
        let mut paint = skia_safe::Paint::default();
        paint.set_color4f(c4, &crate::srgb_color_space());
        Some(paint)
    }

    fn rectangle_brush_to_paint(
        &self,
        brush: Brush,
        width: PhysicalLength,
        height: PhysicalLength,
    ) -> Option<skia_safe::Paint> {
        if let Brush::SolidColor(color) = &brush {
            return self.solid_color_paint(color);
        }
        self.brush_to_paint(brush, width, height)
    }

    fn brush_to_paint(
        &self,
        brush: Brush,
        width: PhysicalLength,
        height: PhysicalLength,
    ) -> Option<skia_safe::Paint> {
        if let Brush::SolidColor(color) = &brush {
            return self.solid_color_paint(color);
        }
        let (mut paint, shader) = Self::brush_to_shader(
            self.default_paint().unwrap_or_default(),
            brush,
            width,
            height,
            self.scale_factor,
        )?;
        paint.set_shader(Some(shader));

        Some(paint)
    }

    fn brush_to_shader(
        mut paint: skia_safe::Paint,
        brush: Brush,
        width: PhysicalLength,
        height: PhysicalLength,
        scale_factor: ScaleFactor,
    ) -> Option<(skia_safe::Paint, skia_safe::Shader)> {
        let resolved = i_slint_core::graphics::resolve_brush(
            &brush,
            euclid::Size2D::from_lengths(width, height),
            scale_factor,
        )?;

        fn gradient<'g>(
            colors: &'g [skia_safe::Color4f],
            pos: &'g [f32],
            in_premul: skia_safe::gradient::interpolation::InPremul,
        ) -> skia_safe::gradient::Gradient<'g> {
            skia_safe::gradient::Gradient::new(
                crate::gradient_colors(colors, pos),
                skia_safe::gradient::Interpolation {
                    in_premul,
                    color_space: skia_safe::gradient::interpolation::ColorSpace::SRGB,
                    ..Default::default()
                },
            )
        }

        match resolved {
            ResolvedBrush::SolidColor(color) => Some(crate::color_shader(&color)),

            ResolvedBrush::LinearGradient(g) => {
                let stops = to_skia_stops(&g.stops);
                let (colors, pos) = stops.as_slices();

                paint.set_dither(true);

                skia_safe::gradient::shaders::linear_gradient(
                    (
                        skia_safe::Point::new(g.start.x, g.start.y),
                        skia_safe::Point::new(g.end.x, g.end.y),
                    ),
                    &gradient(
                        colors,
                        pos,
                        skia_safe::gradient::interpolation::InPremul::Yes,
                    ),
                    None,
                )
            }
            ResolvedBrush::RadialGradient(g) => {
                let stops = to_skia_stops(&g.stops);
                let (colors, pos) = stops.as_slices();

                paint.set_dither(true);

                let mut local_matrix = skia_safe::Matrix::scale((g.radius.get(), g.radius.get()));
                local_matrix.post_translate((g.center.x, g.center.y));
                skia_safe::gradient::shaders::radial_gradient(
                    (skia_safe::Point::new(0., 0.), 1.),
                    &gradient(
                        colors,
                        pos,
                        skia_safe::gradient::interpolation::InPremul::Yes,
                    ),
                    &local_matrix,
                )
            }
            ResolvedBrush::ConicGradient(g) => {
                let stops = to_skia_stops(&g.stops);
                let (colors, pos) = stops.as_slices();

                paint.set_dither(true);

                // Skia's sweep gradient uses 0 degrees at 3 o'clock (east)
                // We want 0 degrees at 12 o'clock (north), so we need to rotate by -90 degrees
                let center = skia_safe::Point::new(g.center.x, g.center.y);
                skia_safe::gradient::shaders::sweep_gradient(
                    center,
                    (0.0, 360.0),
                    &gradient(
                        colors,
                        pos,
                        skia_safe::gradient::interpolation::InPremul::No,
                    ),
                    &skia_safe::Matrix::rotate_deg_pivot(-90.0, center),
                )
            }
        }
        .map(|shader| (paint, shader))
    }

    fn colorize_image(
        &mut self,
        image: skia_safe::Image,
        colorize_brush: Brush,
    ) -> Option<skia_safe::Image> {
        let image_info = crate::image_info(
            image.dimensions(),
            skia_safe::ColorType::RGBA8888,
            skia_safe::AlphaType::Premul,
        );

        Self::brush_to_shader(
            skia_safe::Paint::default(), // Don't use the renderer's default paint because alpha is applied later
            colorize_brush,
            PhysicalLength::new(image.width() as f32),
            PhysicalLength::new(image.height() as f32),
            self.scale_factor,
        )
        .map(|(mut paint, colorize_shader)| {
            let mut surface = self.canvas.new_surface(&image_info, None)?;
            let canvas = surface.canvas();
            canvas.clear(skia_safe::Color::TRANSPARENT);

            paint.set_image_filter(skia_safe::image_filters::blend(
                skia_safe::BlendMode::SrcIn,
                skia_safe::image_filters::image(image, None, None, None),
                skia_safe::image_filters::shader(colorize_shader, None),
                None,
            ));
            canvas.draw_paint(&paint);
            Some(surface.image_snapshot())
        })?
    }

    fn draw_image_impl(
        &mut self,
        item_rc: &ItemRc,
        item: Pin<&dyn RenderImage>,
        dest_rect: PhysicalRect,
    ) {
        #[cfg(target_os = "android")]
        let _item_trace = crate::renderer_trace::Section::new(c"Chatter Skia image item");
        let tiling = item.tiling();

        // TODO: avoid doing creating an SkImage multiple times when the same source is used in multiple image elements
        #[cfg(target_os = "android")]
        let cache_trace = crate::renderer_trace::Section::new(c"Chatter Skia image cache lookup");
        let skia_image = self.image_cache.get_or_update_cache_entry(item_rc, || {
            #[cfg(target_os = "android")]
            let _update_trace =
                crate::renderer_trace::Section::new(c"Chatter Skia image cache update");
            let image = item.source();
            super::cached_image::as_skia_image(
                image,
                &|| item.target_size(),
                if tiling != Default::default() {
                    ImageFit::Preserve
                } else {
                    item.image_fit()
                },
                self.scale_factor,
                self.canvas,
                self.surface,
            )
            .and_then(|skia_image| {
                let brush = item.colorize();
                if !brush.is_transparent() {
                    self.colorize_image(skia_image, brush)
                } else {
                    Some(skia_image)
                }
            })
        });
        #[cfg(target_os = "android")]
        drop(cache_trace);

        let Some(skia_image) = skia_image else { return };
        let source = item.source();
        let source_size = source.size();
        if source_size.is_empty() {
            // Not sure how this can happen, but we've seen with #6280
            // that somehow we end up with a `skia_safe::Image` but a zero
            // source size.
            return;
        }
        // Ordinary images need only one fit. Keep it on the stack; nine-slice
        // fits retain their existing eager evaluation and ordering.
        let single_fit;
        let nine_fits;
        let fits = if let i_slint_core::ImageInner::NineSlice(nine) =
            <&i_slint_core::ImageInner>::from(&source)
        {
            nine_fits = i_slint_core::graphics::fit9slice(
                source_size.cast(),
                nine.1,
                dest_rect.size,
                self.scale_factor,
                item.alignment(),
                tiling,
            )
            .collect::<Vec<_>>();
            nine_fits.as_slice()
        } else {
            single_fit = [i_slint_core::graphics::fit(
                item.image_fit(),
                dest_rect.size,
                item.source_clip()
                    .unwrap_or_else(|| euclid::Rect::from_size(source_size.cast())),
                self.scale_factor,
                item.alignment(),
                tiling,
            )];
            &single_fit
        };

        #[cfg(target_os = "android")]
        let _draw_trace = crate::renderer_trace::Section::new(c"Chatter Skia image draw");
        let _saved_canvas = self.pixel_align_origin_auto_restore();
        for fit in fits {
            self.canvas.save();

            let dst = to_skia_rect(&PhysicalRect::new(fit.offset, fit.size));
            {
                #[cfg(target_os = "android")]
                let _trace = crate::renderer_trace::Section::new(c"Chatter Skia image dst clip");
                #[cfg(target_os = "android")]
                if crate::renderer_trace::enabled() {
                    // Current device clip bounding area BEFORE this clip, not
                    // image coverage, allocation size, or GPU work.
                    let clip = self.canvas.device_clip_bounds();
                    crate::renderer_trace::counter(
                        c"Chatter image current device clip bbox px2",
                        clip.map_or(0, |clip| i64::from(clip.width()) * i64::from(clip.height())),
                    );
                    crate::renderer_trace::counter(
                        c"Chatter image local dst bounds px2",
                        (f64::from(dst.width()) * f64::from(dst.height())) as i64,
                    );
                }
                self.canvas.clip_rect(dst, None, None);
            }
            let src = skia_safe::IRect::from_xywh(
                skia_image.width() * fit.clip_rect.origin.x / source_size.width as i32,
                skia_image.height() * fit.clip_rect.origin.y / source_size.height as i32,
                skia_image.width() * fit.clip_rect.size.width / source_size.width as i32,
                skia_image.height() * fit.clip_rect.size.height / source_size.height as i32,
            );

            let filter_mode: skia_safe::sampling_options::SamplingOptions =
                match item.rendering() {
                    ImageRendering::Pixelated => skia_safe::sampling_options::FilterMode::Nearest,
                    ImageRendering::Smooth | _ => skia_safe::sampling_options::FilterMode::Linear,
                }
                .into();

            if let Some(tiled_offset) = fit.tiled {
                let matrix = Matrix::translate(((fit.offset.x as i32), (fit.offset.y as i32)))
                    * Matrix::scale((
                        fit.source_to_target_x * source_size.width as f32
                            / skia_image.width() as f32,
                        fit.source_to_target_y * source_size.height as f32
                            / skia_image.height() as f32,
                    ))
                    * Matrix::translate((-(tiled_offset.x as i32), -(tiled_offset.y as i32)));
                if let Some(shader) = skia_image
                    .make_subset(
                        self.canvas
                            .recording_context()
                            .as_mut()
                            .map(|c| c.as_recorder() as &mut dyn skia_safe::Recorder),
                        src,
                        skia_safe::image::RequiredProperties::default(),
                    )
                    .and_then(|i| {
                        i.to_shader((TileMode::Repeat, TileMode::Repeat), filter_mode, &matrix)
                    })
                {
                    let mut paint = self.default_paint().unwrap_or_default();
                    paint.set_shader(shader);
                    self.canvas.draw_paint(&paint);
                }
            } else {
                let transform =
                    skia_safe::Matrix::rect_2_rect(skia_safe::Rect::from(src), dst, None)
                        .unwrap_or_default();
                self.canvas.concat(&transform);
                self.canvas.draw_image_with_sampling_options(
                    skia_image.clone(),
                    skia_safe::Point::default(),
                    filter_mode,
                    self.default_paint().as_ref(),
                );
            }

            self.canvas.restore();
        }
    }

    fn render_and_blend_layer(&mut self, item_rc: &ItemRc) -> RenderingResult {
        if let Some((layer_offset, layer_image)) =
            i_slint_core::item_rendering::render_layer(self, item_rc)
        {
            #[cfg(target_os = "android")]
            let _trace = crate::renderer_trace::Section::new(c"Chatter layer blend");
            self.canvas
                .translate(skia_safe::Vector::from((layer_offset.x, layer_offset.y)));
            let _saved_canvas = self.pixel_align_origin_auto_restore();
            self.canvas.draw_image_with_sampling_options(
                layer_image,
                skia_safe::Point::default(),
                skia_safe::sampling_options::FilterMode::Linear,
                self.default_paint().as_ref(),
            );
            RenderingResult::ContinueRenderingWithoutChildren
        } else {
            // Allocation failure (including a cached None) must not hide content.
            RenderingResult::ContinueRenderingChildren
        }
    }

    // Same as pixel_align_origin_auto_restore() but can be used across function calls where
    // `&self` is needed. Returns true if the caller must call `restore()` on `self.canvas`.
    fn save_canvas_and_pixel_align_origin(&self) -> bool {
        let local_to_device = self.canvas.local_to_device_as_3x3();
        if !local_to_device.is_translate() || local_to_device.is_identity() {
            return false;
        }
        let Some(device_to_local) = local_to_device.invert() else {
            return false;
        };
        let mut target_point = local_to_device.map_point(skia_safe::Point::default());

        target_point.x = target_point.x.round();
        target_point.y = target_point.y.round();

        self.canvas.save();

        self.canvas
            .translate(device_to_local.map_point(target_point));

        true
    }

    fn pixel_align_origin_auto_restore(&self) -> Option<skia_safe::canvas::AutoRestoredCanvas<'_>> {
        let local_to_device = self.canvas.local_to_device_as_3x3();
        if !local_to_device.is_translate() || local_to_device.is_identity() {
            return None;
        }
        let device_to_local = local_to_device.invert()?;
        let mut target_point = local_to_device.map_point(skia_safe::Point::default());

        target_point.x = target_point.x.round();
        target_point.y = target_point.y.round();

        let restore_point = skia_safe::AutoCanvasRestore::guard(self.canvas, true);

        self.canvas
            .translate(device_to_local.map_point(target_point));

        Some(restore_point)
    }
}

impl ItemRenderer for SkiaItemRenderer<'_> {
    #[cfg(feature = "painted-scroll-probe")]
    fn observe_painted_item(&mut self, item: &ItemRc) {
        if !i_slint_core::painted_scroll_probe::frame_matches(self.painted_frame) || !self.painted_main_target { return; }
        let geometry = self.painted_geometry();
        self.current_state.painted_mask = i_slint_core::painted_scroll_probe::enter(
            &item.downgrade(), geometry, self.current_state.painted_mask,
            !self.current_state.painted_blocked && self.current_state.alpha == 1.);
    }

    fn global_alpha_transparent(&self) -> bool {
        self.current_state.alpha == 0.0
    }

    fn draw_rectangle(
        &mut self,
        rect: Pin<&dyn i_slint_core::item_rendering::RenderRectangle>,
        _self_rc: &i_slint_core::items::ItemRc,
        size: LogicalSize,
        _cache: &CachedRenderingData,
    ) {
        #[cfg(target_os = "android")]
        let _trace = crate::renderer_trace::Section::new(c"Chatter Skia rectangle item");
        let geometry = PhysicalRect::from(size * self.scale_factor);
        if geometry.is_empty() {
            return;
        }

        let mut paint = match self.rectangle_brush_to_paint(
            rect.background(),
            geometry.width_length(),
            geometry.height_length(),
        ) {
            Some(paint) => paint,
            None => return,
        };
        paint.set_anti_alias(self.needs_anti_alias());
        #[cfg(feature = "painted-scroll-probe")]
        if i_slint_core::painted_scroll_probe::active() {
            self.painted_witness(_self_rc, to_skia_rect(&geometry), &paint, 1);
        }
        self.canvas.draw_rect(to_skia_rect(&geometry), &paint);
    }

    fn draw_border_rectangle(
        &mut self,
        rect: Pin<&dyn i_slint_core::item_rendering::RenderBorderRectangle>,
        _self_rc: &i_slint_core::items::ItemRc,
        size: LogicalSize,
        _: &CachedRenderingData,
    ) {
        #[cfg(target_os = "android")]
        let _trace = crate::renderer_trace::Section::new(c"Chatter Skia border rectangle item");
        let Some(layout) = BorderRectLayout::new(rect, size, self.scale_factor) else {
            return;
        };
        let brush_width = layout.brush_size.width_length();
        let brush_height = layout.brush_size.height_length();

        if let Some(mut fill_paint) =
            self.rectangle_brush_to_paint(rect.background(), brush_width, brush_height)
        {
            let background_rect = to_skia_rrect(&layout.background_rect, &layout.background_radius);
            fill_paint.set_style(skia_safe::PaintStyle::Fill);
            if !background_rect.is_rect() || self.needs_anti_alias() {
                fill_paint.set_anti_alias(true);
            }
            #[cfg(feature = "painted-scroll-probe")]
            if i_slint_core::painted_scroll_probe::active() {
                self.painted_witness(_self_rc, *background_rect.rect(), &fill_paint, 2);
            }
            self.canvas.draw_rrect(background_rect, &fill_paint);
        }

        if layout.border_width.get() > 0.0
            && let Some(mut border_paint) =
                self.rectangle_brush_to_paint(layout.border_color, brush_width, brush_height)
        {
            let border_rect = to_skia_rrect(&layout.border_rect, &layout.border_radius);
            border_paint.set_style(skia_safe::PaintStyle::Stroke);
            border_paint.set_stroke_width(layout.border_width.get());
            if !border_rect.is_rect() || self.needs_anti_alias() {
                border_paint.set_anti_alias(true);
            }
            self.canvas.draw_rrect(border_rect, &border_paint);
        }
    }

    fn draw_window_background(
        &mut self,
        rect: Pin<&dyn i_slint_core::item_rendering::RenderRectangle>,
        _self_rc: &ItemRc,
        _size: LogicalSize,
        _cache: &CachedRenderingData,
    ) {
        // Register a dependency for the partial renderer's dirty tracker. The actual rendering
        // is done earlier in SkiaRenderer, which clears (solid color) or draws (gradient) the
        // background before the item tree is rendered.
        let _ = rect.background();
    }

    fn draw_image(
        &mut self,
        image: Pin<&dyn RenderImage>,
        self_rc: &ItemRc,
        size: LogicalSize,
        _cache: &CachedRenderingData,
    ) {
        let geometry = PhysicalRect::from(size * self.scale_factor);
        if geometry.is_empty() {
            return;
        }
        self.draw_image_impl(self_rc, image, geometry);
    }

    fn draw_text(
        &mut self,
        text: Pin<&dyn RenderText>,
        self_rc: &i_slint_core::items::ItemRc,
        size: LogicalSize,
        _cache: &CachedRenderingData,
    ) {
        #[cfg(target_os = "android")]
        let _trace = crate::renderer_trace::Section::new(c"Chatter Skia text item");
        let restore = self.save_canvas_and_pixel_align_origin();
        sharedparley::draw_text(
            self,
            text,
            Some(self_rc),
            size,
            Some(self.text_layout_cache),
        );
        if restore {
            self.canvas.restore();
        }
    }

    fn draw_text_input(
        &mut self,
        text_input: Pin<&i_slint_core::items::TextInput>,
        self_rc: &i_slint_core::items::ItemRc,
        size: LogicalSize,
    ) {
        #[cfg(target_os = "android")]
        let _trace = crate::renderer_trace::Section::new(c"Chatter Skia text input item");
        let restore = self.save_canvas_and_pixel_align_origin();
        sharedparley::draw_text_input(self, text_input, self_rc, size, self.text_layout_cache);
        if restore {
            self.canvas.restore();
        }
    }

    fn draw_path(
        &mut self,
        path: Pin<&i_slint_core::items::Path>,
        item_rc: &i_slint_core::items::ItemRc,
        size: LogicalSize,
    ) {
        #[cfg(target_os = "android")]
        let _trace = crate::renderer_trace::Section::new(c"Chatter Skia path item");
        let geometry = PhysicalRect::from(size * self.scale_factor);

        let (physical_offset, skpath): (crate::euclid::Vector2D<f32, PhysicalPx>, _) =
            match self.path_cache.get_or_update_cache_entry(item_rc, || {
                let (logical_offset, path_events): (crate::euclid::Vector2D<f32, LogicalPx>, _) =
                    path.fitted_path_events(item_rc)?;

                let mut builder = skia_safe::PathBuilder::new();

                for x in path_events.iter() {
                    match x {
                        lyon_path::Event::Begin { at } => {
                            builder.move_to(to_skia_point(
                                LogicalPoint::from_untyped(at) * self.scale_factor,
                            ));
                        }
                        lyon_path::Event::Line { from: _, to } => {
                            builder.line_to(to_skia_point(
                                LogicalPoint::from_untyped(to) * self.scale_factor,
                            ));
                        }
                        lyon_path::Event::Quadratic { from: _, ctrl, to } => {
                            builder.quad_to(
                                to_skia_point(LogicalPoint::from_untyped(ctrl) * self.scale_factor),
                                to_skia_point(LogicalPoint::from_untyped(to) * self.scale_factor),
                            );
                        }

                        lyon_path::Event::Cubic {
                            from: _,
                            ctrl1,
                            ctrl2,
                            to,
                        } => {
                            builder.cubic_to(
                                to_skia_point(
                                    LogicalPoint::from_untyped(ctrl1) * self.scale_factor,
                                ),
                                to_skia_point(
                                    LogicalPoint::from_untyped(ctrl2) * self.scale_factor,
                                ),
                                to_skia_point(LogicalPoint::from_untyped(to) * self.scale_factor),
                            );
                        }
                        lyon_path::Event::End {
                            last: _,
                            first: _,
                            close,
                        } => {
                            if close {
                                builder.close();
                            }
                        }
                    }
                }

                (logical_offset * self.scale_factor, builder.detach()).into()
            }) {
                Some(offset_and_path) => offset_and_path,
                None => return,
            };

        self.canvas
            .translate((physical_offset.x, physical_offset.y));

        let anti_alias = path.anti_alias();

        // For Path elements with conic gradients, we need to handle the viewbox transformation
        let viewbox_width = path.viewbox_width();
        let viewbox_height = path.viewbox_height();

        let paint = if viewbox_width > 0.0 && viewbox_height > 0.0 {
            // If there's a viewbox, we need to create the gradient in viewbox space
            // and then transform it to the actual size
            let scale_x = geometry.width() / viewbox_width;
            let scale_y = geometry.height() / viewbox_height;

            let paint = self.default_paint().unwrap_or_default();
            if let Some((mut paint, shader)) = Self::brush_to_shader(
                paint,
                path.fill(),
                PhysicalLength::new(viewbox_width),
                PhysicalLength::new(viewbox_height),
                ScaleFactor::new(1.0),
            ) {
                // Apply the viewbox transformation to the shader
                let transform = skia_safe::Matrix::scale((scale_x, scale_y));
                paint.set_shader(shader.with_local_matrix(&transform));
                Some(paint)
            } else {
                None
            }
        } else {
            self.brush_to_paint(
                path.fill(),
                geometry.width_length(),
                geometry.height_length(),
            )
        };

        if let Some(mut fill_paint) = paint {
            fill_paint.set_anti_alias(anti_alias);
            self.canvas.draw_path(&skpath, &fill_paint);
        }
        if let Some(mut border_paint) = self.brush_to_paint(
            path.stroke(),
            geometry.width_length(),
            geometry.height_length(),
        ) {
            border_paint.set_anti_alias(anti_alias);
            border_paint.set_stroke_width((path.stroke_width() * self.scale_factor).get());
            border_paint.set_stroke_cap(match path.stroke_line_cap() {
                i_slint_core::items::LineCap::Round => skia_safe::PaintCap::Round,
                i_slint_core::items::LineCap::Square => skia_safe::PaintCap::Square,
                i_slint_core::items::LineCap::Butt | _ => skia_safe::PaintCap::Butt,
            });
            border_paint.set_stroke_join(match path.stroke_line_join() {
                i_slint_core::items::LineJoin::Round => skia_safe::PaintJoin::Round,
                i_slint_core::items::LineJoin::Bevel => skia_safe::PaintJoin::Bevel,
                i_slint_core::items::LineJoin::Miter | _ => skia_safe::PaintJoin::Miter,
            });
            border_paint.set_stroke_miter(path.stroke_miter_limit());
            border_paint.set_stroke(true);
            self.canvas.draw_path(&skpath, &border_paint);
        }
    }

    fn draw_box_shadow(
        &mut self,
        box_shadow: Pin<&i_slint_core::items::BoxShadow>,
        self_rc: &i_slint_core::items::ItemRc,
        _size: LogicalSize,
    ) {
        #[cfg(target_os = "android")]
        let _trace = crate::renderer_trace::Section::new(c"Chatter Skia shadow item");
        if self.current_state.alpha <= 0.0 {
            return;
        }
        let offset = LogicalPoint::from_lengths(box_shadow.offset_x(), box_shadow.offset_y())
            * self.scale_factor;
        let inset = box_shadow.inset();
        let spread = box_shadow.spread() * self.scale_factor;

        // Drop shadow with no offset / blur / spread is invisible.
        if !inset
            && offset.x == 0.
            && offset.y == 0.
            && box_shadow.blur() == LogicalLength::zero()
            && spread == PhysicalLength::zero()
        {
            return;
        }

        let Some(shadow_options) = i_slint_core::graphics::boxshadowcache::BoxShadowOptions::new(
            self_rc,
            box_shadow,
            self.scale_factor,
        ) else {
            return;
        };

        let drop_draw = if !inset {
            let shape_size = shadow_options.shape_size();
            if shape_size.is_empty() {
                return;
            }
            let pad = shadow_options.blur.get() + spread.get().max(0.);
            let tex_size = shadow_options.drop_texture_size();
            let draw_bounds = skia_safe::Rect::from_xywh(
                offset.x - pad,
                offset.y - pad,
                tex_size.width,
                tex_size.height,
            );
            if self.canvas.quick_reject(&draw_bounds) {
                return;
            }
            let nine_patch = shadow_options.nine_patch_canonical().map(|(_, c)| c);
            Some((draw_bounds, tex_size, shadow_options.blur.get(), nine_patch))
        } else {
            let draw_bounds =
                skia_safe::Rect::from_wh(shadow_options.width.get(), shadow_options.height.get());
            if self.canvas.quick_reject(&draw_bounds) {
                return;
            }
            None
        };

        #[cfg(target_os = "android")]
        let lookup_trace = crate::renderer_trace::Section::new(c"Chatter Skia shadow cache lookup");
        let cached_shadow_image = self.box_shadow_cache.get_box_shadow(
            self_rc,
            self.image_cache,
            box_shadow,
            self.scale_factor,
            |shadow_options| {
                if shadow_options.inset {
                    Self::render_inset_shadow_image(self.canvas, shadow_options)
                } else {
                    Self::render_drop_shadow_image(self.canvas, shadow_options)
                }
            },
        );
        #[cfg(target_os = "android")]
        drop(lookup_trace);

        let cached_shadow_image = match cached_shadow_image {
            Some(img) => img,
            None => return,
        };

        #[cfg(target_os = "android")]
        let _use_trace = crate::renderer_trace::Section::new(c"Chatter Skia shadow use");
        if let Some((draw_bounds, tex_size, blur_px, nine_patch)) = drop_draw {
            let scale = Self::drop_shadow_downscale(blur_px);
            if let Some([cx0, cy0, cx1, cy1]) = nine_patch {
                let img_w = cached_shadow_image.width();
                let img_h = cached_shadow_image.height();
                let l = ((cx0 * scale).round() as i32).clamp(1, (img_w - 2).max(1));
                let t = ((cy0 * scale).round() as i32).clamp(1, (img_h - 2).max(1));
                let r = ((cx1 * scale).round() as i32).clamp(l + 1, (img_w - 1).max(l + 1));
                let b = ((cy1 * scale).round() as i32).clamp(t + 1, (img_h - 1).max(t + 1));
                if r < img_w && b < img_h {
                    let center = skia_safe::IRect::new(l, t, r, b);
                    let paint = self.default_paint();
                    if scale < 1.0 {
                        self.canvas.save();
                        self.canvas.translate((draw_bounds.left, draw_bounds.top));
                        self.canvas.scale((1.0 / scale, 1.0 / scale));
                        let scaled_dst = skia_safe::Rect::from_wh(
                            draw_bounds.width() * scale,
                            draw_bounds.height() * scale,
                        );
                        self.canvas.draw_image_nine(
                            cached_shadow_image,
                            center,
                            scaled_dst,
                            skia_safe::FilterMode::Linear,
                            paint.as_ref(),
                        );
                        self.canvas.restore();
                    } else {
                        self.canvas.draw_image_nine(
                            cached_shadow_image,
                            center,
                            draw_bounds,
                            skia_safe::FilterMode::Linear,
                            paint.as_ref(),
                        );
                    }
                    return;
                }
            }
            if scale < 1.0 {
                let src_rect = skia_safe::Rect::from_wh(
                    (tex_size.width * scale).max(1.0),
                    (tex_size.height * scale).max(1.0),
                );
                let paint = self.default_paint().unwrap_or_default();
                self.canvas.draw_image_rect_with_sampling_options(
                    cached_shadow_image,
                    Some((
                        &src_rect,
                        skia_safe::canvas::SrcRectConstraint::Fast,
                    )),
                    draw_bounds,
                    skia_safe::SamplingOptions::from(skia_safe::FilterMode::Linear),
                    &paint,
                );
            } else {
                self.canvas.draw_image(
                    cached_shadow_image,
                    skia_safe::Point::new(draw_bounds.left, draw_bounds.top),
                    self.default_paint().as_ref(),
                );
            }
        } else {
            // Inset image is sized exactly to the geometry; blit at origin.
            self.canvas.draw_image(
                cached_shadow_image,
                skia_safe::Point::new(0., 0.),
                self.default_paint().as_ref(),
            );
        }
    }

    fn combine_clip(&mut self, rect: LogicalRect, radius: LogicalBorderRadius) -> bool {
        #[cfg(feature = "painted-scroll-probe")]
        if i_slint_core::painted_scroll_probe::active() && !radius.is_zero() {
            self.painted_reject_scope(i_slint_core::painted_scroll_probe::Reason::RoundedClip);
        }
        let rounded_rect =
            to_skia_rrect(&(rect * self.scale_factor), &(radius * self.scale_factor));
        #[cfg(target_os = "android")]
        if rounded_rect.is_complex() {
            let _attempt =
                crate::renderer_trace::Section::new(c"Chatter Skia analytic clip attempt");
            if crate::analytic_clip::apply(self.canvas, &rounded_rect) {
                let _applied =
                    crate::renderer_trace::Section::new(c"Chatter Skia analytic clip applied");
                return self.canvas.local_clip_bounds().is_some();
            }
        }
        self.canvas.clip_rrect(rounded_rect, None, true);
        self.canvas.local_clip_bounds().is_some()
    }

    fn get_current_clip(&self) -> LogicalRect {
        from_skia_rect(&self.canvas.local_clip_bounds().unwrap_or_default()) / self.scale_factor
    }

    fn translate(&mut self, distance: LogicalVector) {
        self.current_state.transform = self.current_state.transform.pre_translate(distance.cast());
        let distance = distance * self.scale_factor;
        self.canvas
            .translate(skia_safe::Vector::from((distance.x, distance.y)));
    }

    fn current_transform(&self) -> i_slint_core::lengths::ItemTransform {
        self.current_state.transform
    }

    fn rotate(&mut self, angle_in_degrees: f32) {
        self.current_state.transform = self
            .current_state
            .transform
            .pre_rotate(euclid::Angle::degrees(angle_in_degrees));
        self.canvas.rotate(angle_in_degrees, None);
    }

    fn scale(&mut self, x_factor: f32, y_factor: f32) {
        self.current_state.transform = self.current_state.transform.pre_scale(x_factor, y_factor);
        self.canvas.scale((x_factor, y_factor));
    }

    fn apply_opacity(&mut self, opacity: f32) {
        self.current_state.alpha *= opacity;
    }

    fn save_state(&mut self) {
        self.canvas.save();
        self.state_stack.push(self.current_state);
    }

    fn restore_state(&mut self) {
        self.current_state = self.state_stack.pop().unwrap();
        self.canvas.restore();
    }

    fn scale_factor(&self) -> ScaleFactor {
        self.scale_factor
    }

    fn draw_cached_pixmap(
        &mut self,
        item_rc: &i_slint_core::items::ItemRc,
        update_fn: &dyn Fn(&mut dyn FnMut(u32, u32, &[u8])),
    ) {
        #[cfg(target_os = "android")]
        let _trace = crate::renderer_trace::Section::new(c"Chatter Skia pixmap item");
        let skia_image = self.image_cache.get_or_update_cache_entry(item_rc, || {
            let mut cached_image = None;
            update_fn(&mut |width: u32, height: u32, data: &[u8]| {
                #[cfg(target_os = "android")]
                let _copy_trace = crate::renderer_trace::Section::new(c"Chatter Skia pixmap copy");
                let image_info = crate::image_info(
                    skia_safe::ISize::new(width as i32, height as i32),
                    skia_safe::ColorType::RGBA8888,
                    skia_safe::AlphaType::Premul,
                );
                cached_image = skia_safe::images::raster_from_data(
                    &image_info,
                    skia_safe::Data::new_copy(data),
                    width as usize * 4,
                );
            });
            cached_image
        });
        let skia_image = match skia_image {
            Some(img) => img,
            None => return,
        };
        let _saved_canvas = self.pixel_align_origin_auto_restore();
        #[cfg(target_os = "android")]
        let _draw_trace = crate::renderer_trace::Section::new(c"Chatter Skia pixmap draw");
        self.canvas
            .draw_image(skia_image, skia_safe::Point::default(), None);
    }

    fn draw_string(&mut self, string: &str, color: i_slint_core::Color) {
        #[cfg(target_os = "android")]
        let _trace = crate::renderer_trace::Section::new(c"Chatter Skia string item");
        sharedparley::draw_text(
            self,
            std::pin::pin!((SharedString::from(string), Brush::from(color))),
            None,
            logical_size_from_api(self.window.size().to_logical(self.scale_factor().get())),
            None,
        );
    }

    fn draw_image_direct(&mut self, image: i_slint_core::graphics::Image) {
        #[cfg(target_os = "android")]
        let _trace = crate::renderer_trace::Section::new(c"Chatter Skia image direct item");
        let skia_image = super::cached_image::as_skia_image(
            image.clone(),
            &|| LogicalSize::from_untyped(image.size().cast()),
            ImageFit::Fill,
            self.scale_factor,
            self.canvas,
            self.surface,
        );

        let skia_image = match skia_image {
            Some(img) => img,
            None => return,
        };

        #[cfg(target_os = "android")]
        let _draw_trace = crate::renderer_trace::Section::new(c"Chatter Skia image direct draw");
        self.canvas.draw_image(
            skia_image,
            skia_safe::Point::default(),
            self.default_paint().as_ref(),
        );
    }

    fn window(&self) -> &i_slint_core::window::WindowInner {
        i_slint_core::window::WindowInner::from_pub(self.window)
    }

    fn as_any(&mut self) -> Option<&mut dyn core::any::Any> {
        None
    }

    fn visit_backdrop(
        &mut self,
        backdrop: Pin<&Backdrop>,
        item_rc: &ItemRc,
        size: LogicalSize,
    ) -> RenderingResult {
        #[cfg(target_os = "android")]
        let _trace = crate::renderer_trace::Section::new(c"Chatter Skia backdrop visit");
        #[cfg(feature = "painted-scroll-probe")]
        self.painted_reject_scope(i_slint_core::painted_scroll_probe::Reason::Backdrop);
        if self.current_state.alpha <= 0.0 {
            return RenderingResult::ContinueRenderingWithoutChildren;
        }
        let physical_size = size * self.scale_factor;
        if physical_size.is_empty() {
            return RenderingResult::ContinueRenderingWithoutChildren;
        }
        let bounds = skia_safe::Rect::from_wh(physical_size.width, physical_size.height);
        // The canvas clip includes this frame's damage region. Backdrop clips its
        // children too, so a rejected layer needs neither sampling nor traversal.
        if self.canvas.quick_reject(&bounds) {
            return RenderingResult::ContinueRenderingWithoutChildren;
        }
        let radius = (backdrop.border_radius() * self.scale_factor)
            .get()
            .max(0.0)
            .min(physical_size.width.min(physical_size.height) * 0.5);
        let length = |v: i_slint_core::lengths::LogicalLength| (v * self.scale_factor).get();
        let mut glass = crate::backdrop::Glass {
            tone: backdrop.tone(),
            // Skia's raster pipeline can avoid running dispersion in the flat
            // centre. Fractional crop boundaries would introduce seams.
            raster_aligned: bounds.width() >= 300.
                && bounds.height() >= 128.
                && self.canvas.recording_context().is_none()
                && {
                    let m = self.canvas.local_to_device_as_3x3();
                    m.is_translate()
                        && m.translate_x().fract() == 0.
                        && m.translate_y().fract() == 0.
                        && bounds.width().fract() == 0.
                        && bounds.height().fract() == 0.
                },
            ..Default::default()
        };
        let top = length(backdrop.panel_top());
        if top > 0. && top < bounds.height() && backdrop.refraction() > 0. {
            let tint = backdrop.group_tint().to_argb_f32();
            glass.panel_top = top;
            glass.orb_radius = length(backdrop.orb_radius());
            glass.orb_y = length(backdrop.orb_y());
            glass.join_distance = length(backdrop.join_distance());
            glass.centers = [length(backdrop.leading_x()), length(backdrop.trailing_x())];
            glass.tint = [tint.red, tint.green, tint.blue, tint.alpha];
        }
        let filter = crate::backdrop::glass_filter(
            bounds,
            (backdrop.blur() * self.scale_factor).get(),
            backdrop.saturation(),
            backdrop.brightness(),
            backdrop.refraction(),
            radius,
            &glass,
        );

        self.save_state();
        // The group shader masks both the gap and the rounded panel. Clipping
        // its bounding box as one round rect would cut off the moving orbs.
        let radius = if glass.panel_top > 0. && filter.is_some() {
            0.
        } else {
            radius
        };
        let rounded = skia_safe::RRect::new_rect_xy(bounds, radius, radius);
        // SaveLayerRec::bounds is only an allocation hint, not a clip. Keep the
        // backdrop confined to this item before the layer samples the canvas;
        // otherwise a small chrome surface can filter the entire chat canvas.
        self.canvas.clip_rrect(rounded, None, true);
        if let Some(filter) = filter {
            // SaveLayerRec's backdrop is initialized across its rectangular bounds.
            // Clear the corner area of that layer before compositing it, even on
            // Skia surfaces where a pre-layer clip does not mask the backdrop.
            let paint = self.default_paint();
            let mut layer = skia_safe::canvas::SaveLayerRec::default()
                .bounds(&bounds)
                .backdrop(&filter)
                .backdrop_tile_mode(skia_safe::TileMode::Clamp);
            if let Some(paint) = paint.as_ref() {
                layer = layer.paint(paint);
            }
            {
                #[cfg(target_os = "android")]
                let _trace =
                    crate::renderer_trace::Section::new(c"Chatter Skia backdrop save layer");
                #[cfg(target_os = "android")]
                if crate::renderer_trace::enabled() {
                    // Bounds are an allocation hint only; neither area is a
                    // measurement of the filter's actual intermediate textures.
                    let clip = self.canvas.device_clip_bounds();
                    crate::renderer_trace::counter(
                        c"Chatter backdrop current device clip bbox px2",
                        clip.map_or(0, |clip| i64::from(clip.width()) * i64::from(clip.height())),
                    );
                    crate::renderer_trace::counter(
                        c"Chatter backdrop local bounds hint px2",
                        (f64::from(bounds.width()) * f64::from(bounds.height())) as i64,
                    );
                }
                self.canvas.save_layer(&layer);
            }
            if radius > 0.0 {
                let mut clear = skia_safe::Paint::default();
                clear.set_anti_alias(true);
                clear.set_blend_mode(skia_safe::BlendMode::Clear);
                self.canvas
                    .draw_drrect(skia_safe::RRect::new_rect(bounds), rounded, &clear);
            }
            self.canvas.restore();
        }
        // Paint children after the filtered backdrop so text and controls stay
        // sharp. The pre-layer clip also applies when effects are disabled.
        let window_adapter = WindowInner::from_pub(self.window).window_adapter();
        i_slint_core::item_rendering::render_item_children(
            self,
            item_rc.item_tree(),
            item_rc.index() as isize,
            &window_adapter,
        );
        self.restore_state();
        RenderingResult::ContinueRenderingWithoutChildren
    }

    fn visit_opacity(
        &mut self,
        opacity_item: Pin<&Opacity>,
        item_rc: &ItemRc,
        _size: LogicalSize,
    ) -> RenderingResult {
        let opacity = opacity_item.opacity();
        #[cfg(feature = "painted-scroll-probe")]
        if opacity != 1.0 {
            self.painted_reject_scope(i_slint_core::painted_scroll_probe::Reason::Opacity);
        }
        // Keep this read inside the renderer's tracked call: doing it in the
        // generic item before PartialRenderer dispatch loses damage tracking.
        if opacity <= 0.0 {
            #[cfg(target_os = "android")]
            let _trace =
                crate::renderer_trace::Section::new(c"Chatter Skia opacity skip transparent");
            return RenderingResult::ContinueRenderingWithoutChildren;
        }
        if Opacity::need_layer(item_rc, opacity) {
            let window_adapter = WindowInner::from_pub(self.window).window_adapter();
            let child_bounds = i_slint_core::properties::evaluate_no_tracking(|| {
                i_slint_core::item_rendering::item_children_bounding_rect(item_rc, &window_adapter)
            });
            if child_bounds.size.width <= 0.0 || child_bounds.size.height <= 0.0 {
                return RenderingResult::ContinueRenderingWithoutChildren;
            }
            let sf = self.scale_factor.get();
            let phys_bounds = skia_safe::Rect::from_xywh(
                child_bounds.origin.x * sf - 2.0,
                child_bounds.origin.y * sf - 2.0,
                child_bounds.size.width * sf + 4.0,
                child_bounds.size.height * sf + 4.0,
            );
            if self.canvas.quick_reject(&phys_bounds) {
                return RenderingResult::ContinueRenderingWithoutChildren;
            }
            {
                #[cfg(target_os = "android")]
                let _trace =
                    crate::renderer_trace::Section::new(c"Chatter Skia opacity save layer");
                #[cfg(target_os = "android")]
                if crate::renderer_trace::enabled() {
                    let clip = self.canvas.device_clip_bounds();
                    crate::renderer_trace::counter(
                        c"Chatter opacity current device clip bbox px2",
                        clip.map_or(0, |clip| i64::from(clip.width()) * i64::from(clip.height())),
                    );
                }
                self.canvas
                    .save_layer_alpha(Some(phys_bounds), (opacity * 255.) as u32);
            }
            self.state_stack.push(self.current_state);
            self.current_state.alpha = 1.0;

            i_slint_core::item_rendering::render_item_children(
                self,
                item_rc.item_tree(),
                item_rc.index() as isize,
                &window_adapter,
            );

            self.current_state = self.state_stack.pop().unwrap();
            self.canvas.restore();
            RenderingResult::ContinueRenderingWithoutChildren
        } else {
            self.apply_opacity(opacity);
            RenderingResult::ContinueRenderingChildren
        }
    }

    fn visit_layer(
        &mut self,
        layer_item: Pin<&Layer>,
        self_rc: &ItemRc,
        _size: LogicalSize,
    ) -> RenderingResult {
        if layer_item.cache_rendering_hint() {
            #[cfg(feature = "painted-scroll-probe")]
            self.painted_reject_scope(i_slint_core::painted_scroll_probe::Reason::CachedLayer);
            self.render_and_blend_layer(self_rc)
        } else {
            self.layer_cache.release(self_rc);
            RenderingResult::ContinueRenderingChildren
        }
    }
}

impl<'a> LayerRenderer<'a> for SkiaItemRenderer<'a> {
    type LayerTarget = skia_safe::Surface;
    type Image = skia_safe::Image;

    fn layer_cache(&self) -> &'a ItemCache<Option<(PhysicalPoint, Self::Image)>> {
        self.layer_cache
    }

    fn create_layer_target(
        &mut self,
        _item_rc: &ItemRc,
        physical_size: euclid::Size2D<f32, PhysicalPx>,
    ) -> Option<Self::LayerTarget> {
        // Called only on a cache miss/dirty entry, including failed allocations.
        #[cfg(target_os = "android")]
        let _trace = crate::renderer_trace::Section::new(c"Chatter layer create");
        let size = to_skia_size(&physical_size).to_ceil();
        // Enforce the texture budget on actual descendant bounds too. Oversized
        // hints render directly, without clipping or changing their contents.
        if size.width <= 0
            || size.height <= 0
            || i64::from(size.width) * i64::from(size.height) > 524_288
        {
            return None;
        }
        let image_info = crate::image_info(
            size,
            skia_safe::ColorType::RGBA8888,
            skia_safe::AlphaType::Premul,
        );
        self.canvas.new_surface(&image_info, None)
    }

    fn render_into_layer(
        &mut self,
        mut surface: Self::LayerTarget,
        item_rc: &ItemRc,
        bounding_rect: LogicalRect,
    ) -> Self::Image {
        #[cfg(target_os = "android")]
        let _trace = crate::renderer_trace::Section::new(c"Chatter layer render");
        let canvas = surface.canvas();
        canvas.clear(skia_safe::Color::TRANSPARENT);

        let mut sub_renderer = SkiaItemRenderer::new(
            canvas,
            self.window,
            self.surface,
            self.image_cache,
            self.layer_cache,
            self.path_cache,
            self.text_layout_cache,
            self.box_shadow_cache,
        );
        sub_renderer.translate(-bounding_rect.origin.to_vector());

        i_slint_core::item_rendering::render_item_children(
            &mut sub_renderer,
            item_rc.item_tree(),
            item_rc.index() as isize,
            &WindowInner::from_pub(self.window).window_adapter(),
        );

        surface.image_snapshot()
    }
}

impl GlyphRenderer for SkiaItemRenderer<'_> {
    type PlatformBrush = skia_safe::Paint;

    fn platform_text_fill_brush(
        &mut self,
        brush: i_slint_core::Brush,
        size: LogicalSize,
    ) -> Option<Self::PlatformBrush> {
        self.brush_to_paint(
            brush,
            size.width_length() * self.scale_factor,
            size.height_length() * self.scale_factor,
        )
    }

    fn platform_brush_for_color(
        &mut self,
        color: &i_slint_core::Color,
    ) -> Option<Self::PlatformBrush> {
        self.solid_color_paint(color)
    }

    fn platform_text_stroke_brush(
        &mut self,
        brush: i_slint_core::Brush,
        physical_stroke_width: f32,
        size: LogicalSize,
    ) -> Option<Self::PlatformBrush> {
        match self.brush_to_paint(
            brush.clone(),
            size.width_length() * self.scale_factor,
            size.height_length() * self.scale_factor,
        ) {
            Some(mut stroke_paint) => {
                stroke_paint.set_style(skia_safe::PaintStyle::Stroke);
                stroke_paint.set_stroke_width(physical_stroke_width);
                // Set stroke cap/join/miter to match FemtoVG
                stroke_paint.set_stroke_cap(skia_safe::PaintCap::Butt);
                stroke_paint.set_stroke_join(skia_safe::PaintJoin::Miter);
                stroke_paint.set_stroke_miter(10.0);
                Some(stroke_paint)
            }
            None => None,
        }
    }

    fn draw_glyph_run(
        &mut self,
        font: &sharedparley::parley::FontData,
        font_size: PhysicalLength,
        _normalized_coords: &[i16],
        synthesis: &fontique::Synthesis,
        brush: Self::PlatformBrush,
        y_offset: sharedparley::PhysicalLength,
        glyphs_it: &mut dyn Iterator<Item = sharedparley::parley::layout::Glyph>,
    ) {
        #[cfg(target_os = "android")]
        let _trace = crate::renderer_trace::Section::new(c"Chatter Skia glyph run");
        let Some(type_face) = crate::font_cache::FONT_CACHE
            .with_borrow_mut(|font_cache| font_cache.font_with_variations(font, synthesis))
        else {
            return;
        };
        let mut font = skia_safe::Font::from_typeface(type_face, font_size.get());
        font.set_subpixel(true);

        // A 31-entry prefix spills at 32, avoiding a 33-entry growth baseline.
        const INLINE_GLYPHS: usize = 31;
        let mut inline_ids = [0; INLINE_GLYPHS];
        let mut inline_positions = [skia_safe::Point::default(); INLINE_GLYPHS];
        let mut inline_len = 0;
        let mut mapped = glyphs_it.map(|g| {
            (
                g.id as skia_safe::GlyphId,
                skia_safe::Point::new(g.x, g.y + y_offset.get()),
            )
        });
        // Keep the iterator's reservation hint for known long runs.
        let hint = mapped.size_hint();
        // Preserve the original reservation path for inexact positive lower bounds.
        let heap: Option<(Vec<_>, Vec<_>)> = if hint.0 > INLINE_GLYPHS
            || (hint.0 > 0 && hint.1 != Some(hint.0))
        {
            Some(mapped.unzip())
        } else {
            for (id, position) in mapped.by_ref().take(INLINE_GLYPHS) {
                inline_ids[inline_len] = id;
                inline_positions[inline_len] = position;
                inline_len += 1;
            }
            if inline_len == INLINE_GLYPHS {
                mapped.next().map(|overflow| {
                    inline_ids
                        .iter()
                        .copied()
                        .zip(inline_positions.iter().copied())
                        .chain(core::iter::once(overflow))
                        .chain(mapped)
                        .unzip()
                })
            } else {
                None
            }
        };
        let (glyph_ids, glyph_positions) = match &heap {
            Some((ids, positions)) => (ids.as_slice(), positions.as_slice()),
            None => (&inline_ids[..inline_len], &inline_positions[..inline_len]),
        };

        #[cfg(target_os = "android")]
        let _draw_trace = crate::renderer_trace::Section::new(c"Chatter Skia glyph draw");
        self.canvas.draw_glyphs_at(
            &glyph_ids,
            skia_safe::canvas::GlyphPositions::Points(&glyph_positions),
            skia_safe::Point::default(),
            &font,
            &brush,
        );
    }

    fn fill_rectangle(
        &mut self,
        physical_rect: sharedparley::PhysicalRect,
        paint: Self::PlatformBrush,
        radius: sharedparley::PhysicalLength,
        border: Option<sharedparley::RectangleBorder<Self::PlatformBrush>>,
    ) {
        let rect = skia_safe::Rect::from_xywh(
            physical_rect.min_x(),
            physical_rect.min_y(),
            physical_rect.width(),
            physical_rect.height(),
        );

        if radius.get() <= 0.0 && border.is_none() {
            self.canvas.draw_rect(rect, &paint);
            return;
        }

        let rrect = skia_safe::RRect::new_rect_xy(rect, radius.get(), radius.get());
        self.canvas.draw_rrect(rrect, &paint);

        if let Some(sharedparley::RectangleBorder {
            brush: mut stroke_paint,
            width,
        }) = border
            && width.get() > 0.0
        {
            stroke_paint.set_style(skia_safe::PaintStyle::Stroke);
            stroke_paint.set_stroke_width(width.get());
            stroke_paint.set_anti_alias(true);
            self.canvas.draw_rrect(rrect, &stroke_paint);
        }
    }
}

pub fn from_skia_rect(rect: &skia_safe::Rect) -> PhysicalRect {
    let top_left = euclid::Point2D::new(rect.left, rect.top);
    let bottom_right = euclid::Point2D::new(rect.right, rect.bottom);
    euclid::Box2D::new(top_left, bottom_right).to_rect()
}

pub fn to_skia_rect(rect: &PhysicalRect) -> skia_safe::Rect {
    skia_safe::Rect::from_xywh(
        rect.origin.x,
        rect.origin.y,
        rect.size.width,
        rect.size.height,
    )
}

pub fn to_skia_rrect(rect: &PhysicalRect, radius: &PhysicalBorderRadius) -> skia_safe::RRect {
    if let Some(radius) = radius.as_uniform() {
        skia_safe::RRect::new_rect_xy(to_skia_rect(rect), radius, radius)
    } else {
        skia_safe::RRect::new_rect_radii(
            to_skia_rect(rect),
            &[
                skia_safe::Point::new(radius.top_left, radius.top_left),
                skia_safe::Point::new(radius.top_right, radius.top_right),
                skia_safe::Point::new(radius.bottom_right, radius.bottom_right),
                skia_safe::Point::new(radius.bottom_left, radius.bottom_left),
            ],
        )
    }
}

impl ItemRendererFeatures for SkiaItemRenderer<'_> {
    const SUPPORTS_BACKDROP: bool = true;
    const SUPPORTS_TRANSFORMATIONS: bool = true;
}

pub fn to_skia_point(point: PhysicalPoint) -> skia_safe::Point {
    skia_safe::Point::new(point.x, point.y)
}

pub fn to_skia_size(size: &PhysicalSize) -> skia_safe::Size {
    skia_safe::Size::new(size.width, size.height)
}

const INLINE_GRADIENT_STOPS: usize = 8;

enum SkiaStops {
    Inline {
        colors: [skia_safe::Color4f; INLINE_GRADIENT_STOPS],
        positions: [f32; INLINE_GRADIENT_STOPS],
        len: usize,
    },
    Heap(Vec<skia_safe::Color4f>, Vec<f32>),
}

impl SkiaStops {
    fn as_slices(&self) -> (&[skia_safe::Color4f], &[f32]) {
        match self {
            Self::Inline { colors, positions, len } => (&colors[..*len], &positions[..*len]),
            Self::Heap(colors, positions) => (colors, positions),
        }
    }
}

/// Skia copies these call-local slices synchronously during shader construction.
/// The result is gamma encoded sRGB, like the `slint::Color` it comes from.
fn to_skia_stops(stops: &[i_slint_core::graphics::GradientStop]) -> SkiaStops {
    if stops.len() <= INLINE_GRADIENT_STOPS {
        let mut colors = [skia_safe::Color4f::new(0.0, 0.0, 0.0, 0.0); INLINE_GRADIENT_STOPS];
        let mut positions = [0.0; INLINE_GRADIENT_STOPS];
        for (index, stop) in stops.iter().enumerate() {
            colors[index] = to_skia_color4f(&stop.color);
            positions[index] = stop.position;
        }
        SkiaStops::Inline { colors, positions, len: stops.len() }
    } else {
        let (colors, positions) = stops
            .iter()
            .map(|s| (to_skia_color4f(&s.color), s.position))
            .unzip();
        SkiaStops::Heap(colors, positions)
    }
}

pub fn to_skia_color(col: &Color) -> skia_safe::Color {
    skia_safe::Color::from_argb(col.alpha(), col.red(), col.green(), col.blue())
}

/// Gamma encoded sRGB as well, see [`to_skia_color`].
pub fn to_skia_color4f(col: &Color) -> skia_safe::Color4f {
    to_skia_color(col).into()
}
