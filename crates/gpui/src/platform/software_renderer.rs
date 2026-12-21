//! A CPU (software) headless renderer for GPUI.
//!
//! `PlatformHeadlessRenderer` has only a macOS implementation
//! (`MetalHeadlessRenderer`); Linux and Windows have none, so
//! `render_to_image()` bails with "no HeadlessRenderer configured". This module
//! provides a GPU-independent renderer that rasterizes a [`Scene`] with
//! `tiny-skia`, so visual-regression tests can capture pixels on every desktop
//! platform.
//!
//! Only names and sizes are ever logged; pixel values never leave the image.

use crate::color::BackgroundTag;
use crate::{
    AtlasKey, AtlasTextureId, AtlasTile, Background, Bounds, ContentMask, Corners, DevicePixels,
    Hsla, PaddedBool32, PlatformAtlas, PlatformHeadlessRenderer, Point, PrimitiveBatch, Rgba,
    ScaledPixels, Scene, Size, TileId,
};
use anyhow::{Context as _, Result};
use std::borrow::Cow;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

/// A retained sprite's raw pixel bytes and their size.
struct RetainedTile {
    pixels: Vec<u8>,
    size: Size<DevicePixels>,
}

/// A CPU-side sprite atlas that retains the raw bytes produced by the `build`
/// closure instead of uploading them to a GPU texture. The software renderer
/// blits them directly.
pub struct SoftwareAtlas {
    state: Mutex<SoftwareAtlasState>,
}

struct SoftwareAtlasState {
    next_tile_id: u32,
    tiles: HashMap<AtlasKey, AtlasTile>,
    pixels: HashMap<u32, RetainedTile>,
}

impl SoftwareAtlas {
    /// Create an empty software sprite atlas.
    pub fn new() -> Self {
        SoftwareAtlas {
            state: Mutex::new(SoftwareAtlasState {
                next_tile_id: 0,
                tiles: HashMap::default(),
                pixels: HashMap::default(),
            }),
        }
    }

    /// Read back a tile's retained pixels for rasterization.
    fn tile_pixels(&self, tile: &AtlasTile) -> Option<(Vec<u8>, Size<DevicePixels>)> {
        let state = self.state.lock().unwrap();
        state
            .pixels
            .get(&tile.tile_id.0)
            .map(|tile| (tile.pixels.clone(), tile.size))
    }
}

impl PlatformAtlas for SoftwareAtlas {
    fn get_or_insert_with<'a>(
        &self,
        key: &AtlasKey,
        build: &mut dyn FnMut() -> Result<Option<(Size<DevicePixels>, Cow<'a, [u8]>)>>,
    ) -> Result<Option<AtlasTile>> {
        {
            let state = self.state.lock().unwrap();
            if let Some(tile) = state.tiles.get(key) {
                return Ok(Some(*tile));
            }
        }

        let Some((size, pixels)) = build()? else {
            return Ok(None);
        };

        let mut state = self.state.lock().unwrap();
        state.next_tile_id += 1;
        let tile_id = state.next_tile_id;
        let tile = AtlasTile {
            texture_id: AtlasTextureId {
                index: tile_id,
                kind: key.texture_kind(),
            },
            tile_id: TileId(tile_id),
            padding: 0,
            bounds: Bounds {
                origin: Point::default(),
                size,
            },
        };
        state.tiles.insert(key.clone(), tile);
        state.pixels.insert(
            tile_id,
            RetainedTile {
                pixels: pixels.into_owned(),
                size,
            },
        );
        Ok(Some(tile))
    }

    fn remove(&self, key: &AtlasKey) {
        let mut state = self.state.lock().unwrap();
        if let Some(tile) = state.tiles.remove(key) {
            state.pixels.remove(&tile.tile_id.0);
        }
    }

    fn contains(&self, key: &AtlasKey) -> bool {
        self.state.lock().unwrap().tiles.contains_key(key)
    }
}

fn hsla_to_color(hsla: Hsla) -> tiny_skia::ColorU8 {
    let rgba: Rgba = hsla.into();
    tiny_skia::ColorU8::from_rgba(
        (rgba.r * 255.0).round() as u8,
        (rgba.g * 255.0).round() as u8,
        (rgba.b * 255.0).round() as u8,
        (rgba.a * 255.0).round() as u8,
    )
}

fn solid_paint(hsla: Hsla) -> tiny_skia::Paint<'static> {
    let color = hsla_to_color(hsla);
    let mut paint = tiny_skia::Paint::default();
    paint.set_color_rgba8(color.red(), color.green(), color.blue(), color.alpha());
    paint
}

fn bounds_to_rect(bounds: Bounds<ScaledPixels>) -> Option<tiny_skia::Rect> {
    tiny_skia::Rect::from_xywh(
        bounds.origin.x.0,
        bounds.origin.y.0,
        bounds.size.width.0,
        bounds.size.height.0,
    )
}

fn clamp_radii(corners: Corners<ScaledPixels>, width: f32, height: f32) -> [f32; 4] {
    let max_radius = width.min(height) / 2.0;
    [
        corners.top_left.0.clamp(0.0, max_radius),
        corners.top_right.0.clamp(0.0, max_radius),
        corners.bottom_right.0.clamp(0.0, max_radius),
        corners.bottom_left.0.clamp(0.0, max_radius),
    ]
}

/// A rounded rectangle path. tiny-skia has no `RRect` primitive, so the four
/// corners are drawn as cubic-Bezier quarter-circle approximations.
fn rounded_rect_path(
    bounds: Bounds<ScaledPixels>,
    corners: Corners<ScaledPixels>,
) -> Option<tiny_skia::Path> {
    let rect = bounds_to_rect(bounds)?;
    let (left, top, right, bottom) = (rect.left(), rect.top(), rect.right(), rect.bottom());
    let [tl, tr, br, bl] = clamp_radii(corners, rect.width(), rect.height());
    // Distance from a corner's control points to the corner point for a cubic
    // Bezier that approximates a quarter circle.
    const KAPPA: f32 = 0.552_284_8;

    let mut builder = tiny_skia::PathBuilder::new();
    builder.move_to(left + tl, top);

    builder.line_to(right - tr, top);
    if tr > 0.0 {
        let k = tr * KAPPA;
        builder.cubic_to(right - tr + k, top, right, top + tr - k, right, top + tr);
    } else {
        builder.line_to(right, top);
    }

    builder.line_to(right, bottom - br);
    if br > 0.0 {
        let k = br * KAPPA;
        builder.cubic_to(
            right,
            bottom - br + k,
            right - br + k,
            bottom,
            right - br,
            bottom,
        );
    } else {
        builder.line_to(right, bottom);
    }

    builder.line_to(left + bl, bottom);
    if bl > 0.0 {
        let k = bl * KAPPA;
        builder.cubic_to(
            left + bl - k,
            bottom,
            left,
            bottom - bl + k,
            left,
            bottom - bl,
        );
    } else {
        builder.line_to(left, bottom);
    }

    builder.line_to(left, top + tl);
    if tl > 0.0 {
        let k = tl * KAPPA;
        builder.cubic_to(left, top + tl - k, left + tl - k, top, left + tl, top);
    } else {
        builder.line_to(left, top);
    }

    builder.close();
    builder.finish()
}

/// A path combining an outer rounded rect and an inner rounded rect, filled
/// with the even-odd rule so the inner rect is a hole. Used for borders and
/// inset shadows.
fn ring_path(
    outer_bounds: Bounds<ScaledPixels>,
    outer_corners: Corners<ScaledPixels>,
    inner_bounds: Bounds<ScaledPixels>,
    inner_corners: Corners<ScaledPixels>,
) -> Option<tiny_skia::Path> {
    let outer = rounded_rect_path(outer_bounds, outer_corners)?;
    let inner = rounded_rect_path(inner_bounds, inner_corners)?;
    let mut builder = tiny_skia::PathBuilder::new();
    builder.push_path(&outer);
    builder.push_path(&inner);
    builder.finish()
}

/// The background of a quad. Linear gradients are interpolated in sRGB space
/// (the GPU renderer interpolates in a gamma-corrected space); patterns and
/// checkerboards fall back to their solid color.
fn background_paint(
    bounds: Bounds<ScaledPixels>,
    background: &Background,
) -> tiny_skia::Paint<'static> {
    if background.tag == BackgroundTag::LinearGradient {
        return linear_gradient_paint(bounds, background);
    }
    solid_paint(background.solid)
}

fn linear_gradient_paint(
    bounds: Bounds<ScaledPixels>,
    background: &Background,
) -> tiny_skia::Paint<'static> {
    let angle = background.gradient_angle_or_pattern_height;
    // -90 degrees matches the CSS gradient convention used by the GPU renderer.
    let radians = ((angle % 360.0) - 90.0).to_radians();
    let mut direction = (radians.cos(), radians.sin());

    let size = (bounds.size.width.0, bounds.size.height.0);
    if size.0 > size.1 {
        direction.1 *= size.1 / size.0;
    } else {
        direction.0 *= size.0 / size.1;
    }

    // The gradient is sampled along whichever axis dominates the direction, so
    // the 0..1 range spans that axis regardless of the direction's magnitude.
    let along = if direction.0.abs() > direction.1.abs() {
        size.0
    } else {
        size.1
    };
    let half = along / 2.0;
    let center = (
        bounds.origin.x.0 + size.0 / 2.0,
        bounds.origin.y.0 + size.1 / 2.0,
    );

    let length = (direction.0 * direction.0 + direction.1 * direction.1).sqrt();
    let unit = (direction.0 / length, direction.1 / length);

    let stop0 = background.colors[0].percentage;
    let stop1 = background.colors[1].percentage;
    let start_offset = stop0 * along - half;
    let end_offset = stop1 * along - half;

    let start = tiny_skia::Point::from_xy(
        center.0 + unit.0 * start_offset,
        center.1 + unit.1 * start_offset,
    );
    let end = tiny_skia::Point::from_xy(
        center.0 + unit.0 * end_offset,
        center.1 + unit.1 * end_offset,
    );

    let color0 = hsla_to_color(background.colors[0].color);
    let color1 = hsla_to_color(background.colors[1].color);
    let shader = tiny_skia::LinearGradient::new(
        start,
        end,
        vec![
            tiny_skia::GradientStop::new(
                0.0,
                tiny_skia::Color::from_rgba8(
                    color0.red(),
                    color0.green(),
                    color0.blue(),
                    color0.alpha(),
                ),
            ),
            tiny_skia::GradientStop::new(
                1.0,
                tiny_skia::Color::from_rgba8(
                    color1.red(),
                    color1.green(),
                    color1.blue(),
                    color1.alpha(),
                ),
            ),
        ],
        tiny_skia::SpreadMode::Pad,
        tiny_skia::Transform::identity(),
    )
    .unwrap_or_else(|| {
        tiny_skia::Shader::SolidColor(tiny_skia::Color::from_rgba8(
            color0.red(),
            color0.green(),
            color0.blue(),
            color0.alpha(),
        ))
    });

    let mut paint = tiny_skia::Paint::default();
    paint.shader = shader;
    paint
}

fn bounds_contain(outer: &Bounds<ScaledPixels>, inner: &Bounds<ScaledPixels>) -> bool {
    outer.origin.x.0 <= inner.origin.x.0
        && outer.origin.y.0 <= inner.origin.y.0
        && outer.origin.x.0 + outer.size.width.0 >= inner.origin.x.0 + inner.size.width.0
        && outer.origin.y.0 + outer.size.height.0 >= inner.origin.y.0 + inner.size.height.0
}

fn pixmap_to_rgba(pixmap: &tiny_skia::Pixmap) -> image::RgbaImage {
    let (width, height) = (pixmap.width(), pixmap.height());
    let mut pixels = Vec::with_capacity(width as usize * height as usize * 4);
    for pixel in pixmap.pixels() {
        let color = pixel.demultiply();
        pixels.push(color.red());
        pixels.push(color.green());
        pixels.push(color.blue());
        pixels.push(color.alpha());
    }
    image::RgbaImage::from_raw(width, height, pixels).expect("pixmap dimensions are non-zero")
}

fn rgba_to_pixmap(image: &image::RgbaImage) -> Option<tiny_skia::Pixmap> {
    let mut pixmap = tiny_skia::Pixmap::new(image.width(), image.height())?;
    for (index, pixel) in image.pixels().enumerate() {
        let color = tiny_skia::ColorU8::from_rgba(pixel.0[0], pixel.0[1], pixel.0[2], pixel.0[3]);
        pixmap.pixels_mut()[index] = color.premultiply();
    }
    Some(pixmap)
}

/// How a primitive should be clipped.
enum Clip {
    /// The primitive is fully outside its content mask and must not be drawn.
    Skip,
    /// Draw without a clip mask (the content mask covers the whole surface).
    Unclipped,
    /// Draw clipped to this mask.
    Mask(tiny_skia::Mask),
}

impl Clip {
    fn as_mask(&self) -> Option<&tiny_skia::Mask> {
        match self {
            Clip::Mask(mask) => Some(mask),
            _ => None,
        }
    }
}

/// A software [`PlatformHeadlessRenderer`] that rasterizes the scene with
/// `tiny-skia` and returns the result as an RGBA image.
pub struct SoftwareHeadlessRenderer {
    atlas: Arc<SoftwareAtlas>,
}

impl SoftwareHeadlessRenderer {
    /// Create a software headless renderer with a fresh sprite atlas.
    pub fn new() -> Self {
        SoftwareHeadlessRenderer {
            atlas: Arc::new(SoftwareAtlas::new()),
        }
    }

    fn rasterize(&self, scene: &Scene, size: Size<DevicePixels>) -> Result<tiny_skia::Pixmap> {
        let width = size.width.0.max(0) as u32;
        let height = size.height.0.max(0) as u32;
        let mut pixmap = tiny_skia::Pixmap::new(width, height)
            .context("allocating the software render target")?;
        let target = Bounds {
            origin: Point::default(),
            size: Size {
                width: ScaledPixels(width as f32),
                height: ScaledPixels(height as f32),
            },
        };

        for batch in scene.batches() {
            match batch {
                PrimitiveBatch::Shadows(range) => {
                    for shadow in &scene.shadows[range] {
                        self.draw_shadow(&mut pixmap, shadow, &target);
                    }
                }
                PrimitiveBatch::Quads(range) => {
                    for quad in &scene.quads[range] {
                        self.draw_quad(&mut pixmap, quad, &target);
                    }
                }
                PrimitiveBatch::Paths(range) => {
                    for path in &scene.paths[range] {
                        self.draw_path(&mut pixmap, path, &target);
                    }
                }
                PrimitiveBatch::Underlines(range) => {
                    for underline in &scene.underlines[range] {
                        self.draw_underline(&mut pixmap, underline, &target);
                    }
                }
                PrimitiveBatch::MonochromeSprites { range, .. } => {
                    for sprite in &scene.monochrome_sprites[range] {
                        self.draw_monochrome_sprite(&mut pixmap, sprite, &target);
                    }
                }
                PrimitiveBatch::SubpixelSprites { range, .. } => {
                    for sprite in &scene.subpixel_sprites[range] {
                        self.draw_subpixel_sprite(&mut pixmap, sprite, &target);
                    }
                }
                PrimitiveBatch::PolychromeSprites { range, .. } => {
                    for sprite in &scene.polychrome_sprites[range] {
                        self.draw_polychrome_sprite(&mut pixmap, sprite, &target);
                    }
                }
                PrimitiveBatch::Surfaces(_) => {
                    // Video surfaces are macOS-only and intentionally skipped.
                }
            }
        }

        Ok(pixmap)
    }

    fn clip(
        &self,
        pixmap: &tiny_skia::Pixmap,
        content_mask: &ContentMask<ScaledPixels>,
        target: &Bounds<ScaledPixels>,
    ) -> Clip {
        let clip = content_mask.bounds.intersect(target);
        if clip.is_empty() {
            return Clip::Skip;
        }
        if bounds_contain(&content_mask.bounds, target) {
            return Clip::Unclipped;
        }
        let Some(rect) = bounds_to_rect(clip) else {
            return Clip::Skip;
        };
        let Some(mut mask) = tiny_skia::Mask::new(pixmap.width(), pixmap.height()) else {
            return Clip::Unclipped;
        };
        mask.fill_path(
            &tiny_skia::PathBuilder::from_rect(rect),
            tiny_skia::FillRule::Winding,
            true,
            tiny_skia::Transform::identity(),
        );
        Clip::Mask(mask)
    }

    fn draw_quad(
        &self,
        pixmap: &mut tiny_skia::Pixmap,
        quad: &crate::Quad,
        target: &Bounds<ScaledPixels>,
    ) {
        let clip = self.clip(pixmap, &quad.content_mask, target);
        if matches!(clip, Clip::Skip) {
            return;
        }
        let mask_ref = clip.as_mask();

        if !quad.background.is_transparent() {
            if let Some(path) = rounded_rect_path(quad.bounds, quad.corner_radii) {
                let paint = background_paint(quad.bounds, &quad.background);
                pixmap.fill_path(
                    &path,
                    &paint,
                    tiny_skia::FillRule::Winding,
                    tiny_skia::Transform::identity(),
                    mask_ref,
                );
            }
        }

        let has_border = !quad.border_color.is_transparent()
            && (quad.border_widths.top.0 > 0.0
                || quad.border_widths.right.0 > 0.0
                || quad.border_widths.bottom.0 > 0.0
                || quad.border_widths.left.0 > 0.0);
        if has_border {
            let inner_bounds = Bounds {
                origin: Point {
                    x: ScaledPixels(quad.bounds.origin.x.0 + quad.border_widths.left.0),
                    y: ScaledPixels(quad.bounds.origin.y.0 + quad.border_widths.top.0),
                },
                size: Size {
                    width: ScaledPixels(
                        (quad.bounds.size.width.0
                            - quad.border_widths.left.0
                            - quad.border_widths.right.0)
                            .max(0.0),
                    ),
                    height: ScaledPixels(
                        (quad.bounds.size.height.0
                            - quad.border_widths.top.0
                            - quad.border_widths.bottom.0)
                            .max(0.0),
                    ),
                },
            };
            let inner_corners = Corners {
                top_left: ScaledPixels(
                    (quad.corner_radii.top_left.0
                        - quad.border_widths.top.0.min(quad.border_widths.left.0))
                    .max(0.0),
                ),
                top_right: ScaledPixels(
                    (quad.corner_radii.top_right.0
                        - quad.border_widths.top.0.min(quad.border_widths.right.0))
                    .max(0.0),
                ),
                bottom_right: ScaledPixels(
                    (quad.corner_radii.bottom_right.0
                        - quad.border_widths.bottom.0.min(quad.border_widths.right.0))
                    .max(0.0),
                ),
                bottom_left: ScaledPixels(
                    (quad.corner_radii.bottom_left.0
                        - quad.border_widths.bottom.0.min(quad.border_widths.left.0))
                    .max(0.0),
                ),
            };
            if let Some(ring) =
                ring_path(quad.bounds, quad.corner_radii, inner_bounds, inner_corners)
            {
                // Dashed borders render solid here; the dash pattern is a GPU
                // shader detail not worth reproducing in the software path.
                let paint = solid_paint(quad.border_color);
                pixmap.fill_path(
                    &ring,
                    &paint,
                    tiny_skia::FillRule::EvenOdd,
                    tiny_skia::Transform::identity(),
                    mask_ref,
                );
            }
        }
    }

    fn draw_path(
        &self,
        pixmap: &mut tiny_skia::Pixmap,
        path: &crate::Path<ScaledPixels>,
        target: &Bounds<ScaledPixels>,
    ) {
        let clip = self.clip(pixmap, &path.content_mask, target);
        if matches!(clip, Clip::Skip) {
            return;
        }
        // Gradient paths are rare; fall back to solid and skip transparent ones.
        let Some(color) = path.color.as_solid() else {
            return;
        };
        if color.is_transparent() {
            return;
        }
        let paint = solid_paint(color);
        let mask_ref = clip.as_mask();
        for triangle in path.vertices.chunks_exact(3) {
            let mut builder = tiny_skia::PathBuilder::new();
            builder.move_to(triangle[0].xy_position.x.0, triangle[0].xy_position.y.0);
            builder.line_to(triangle[1].xy_position.x.0, triangle[1].xy_position.y.0);
            builder.line_to(triangle[2].xy_position.x.0, triangle[2].xy_position.y.0);
            builder.close();
            if let Some(triangle_path) = builder.finish() {
                // Curved edges are approximated by the flat triangle; the GPU
                // renderer carves them out with a quadratic-bezier SDF that a
                // raster-only backend can't reproduce.
                pixmap.fill_path(
                    &triangle_path,
                    &paint,
                    tiny_skia::FillRule::Winding,
                    tiny_skia::Transform::identity(),
                    mask_ref,
                );
            }
        }
    }

    fn draw_underline(
        &self,
        pixmap: &mut tiny_skia::Pixmap,
        underline: &crate::Underline,
        target: &Bounds<ScaledPixels>,
    ) {
        let clip = self.clip(pixmap, &underline.content_mask, target);
        if matches!(clip, Clip::Skip) {
            return;
        }
        if underline.color.is_transparent() {
            return;
        }
        let Some(rect) = bounds_to_rect(underline.bounds) else {
            return;
        };
        let paint = solid_paint(underline.color);
        // Wavy underlines render as a solid line; the sine shape is a shader
        // detail not reproduced here.
        pixmap.fill_rect(
            rect,
            &paint,
            tiny_skia::Transform::identity(),
            clip.as_mask(),
        );
    }

    fn draw_shadow(
        &self,
        pixmap: &mut tiny_skia::Pixmap,
        shadow: &crate::Shadow,
        target: &Bounds<ScaledPixels>,
    ) {
        let clip = self.clip(pixmap, &shadow.content_mask, target);
        if matches!(clip, Clip::Skip) {
            return;
        }
        if shadow.color.is_transparent() {
            return;
        }

        let (path, bounds, fill_rule) = if shadow.inset == 0 {
            (
                rounded_rect_path(shadow.bounds, shadow.corner_radii),
                shadow.bounds,
                tiny_skia::FillRule::Winding,
            )
        } else {
            (
                ring_path(
                    shadow.element_bounds,
                    shadow.element_corner_radii,
                    shadow.bounds,
                    shadow.corner_radii,
                ),
                shadow.element_bounds,
                tiny_skia::FillRule::EvenOdd,
            )
        };
        let Some(path) = path else {
            return;
        };

        self.draw_blurred_path(
            pixmap,
            &path,
            bounds,
            fill_rule,
            shadow.color,
            shadow.blur_radius.0,
            clip.as_mask(),
        );
    }

    fn draw_blurred_path(
        &self,
        pixmap: &mut tiny_skia::Pixmap,
        path: &tiny_skia::Path,
        path_bounds: Bounds<ScaledPixels>,
        fill_rule: tiny_skia::FillRule,
        color: Hsla,
        blur_radius: f32,
        mask: Option<&tiny_skia::Mask>,
    ) {
        if blur_radius <= 0.0 {
            let paint = solid_paint(color);
            pixmap.fill_path(
                path,
                &paint,
                fill_rule,
                tiny_skia::Transform::identity(),
                mask,
            );
            return;
        }

        let margin = (3.0 * blur_radius).ceil() as u32;
        let width = path_bounds.size.width.0.max(0.0) as u32 + 2 * margin;
        let height = path_bounds.size.height.0.max(0.0) as u32 + 2 * margin;
        let Some(mut temp) = tiny_skia::Pixmap::new(width, height) else {
            return;
        };
        let translate = tiny_skia::Transform::from_translate(
            margin as f32 - path_bounds.origin.x.0,
            margin as f32 - path_bounds.origin.y.0,
        );
        let paint = solid_paint(color);
        temp.fill_path(path, &paint, fill_rule, translate, None);

        // tiny-skia has no blur filter, so blur the straight-alpha image via
        // the `image` crate and convert back. Blurring straight alpha keeps the
        // shadow's color uniform while only the coverage softens, which is what
        // a drop/inset shadow needs.
        let rgba = pixmap_to_rgba(&temp);
        let blurred = image::imageops::blur(&rgba, blur_radius);
        let Some(blurred_pixmap) = rgba_to_pixmap(&blurred) else {
            return;
        };

        let paint = tiny_skia::PixmapPaint::default();
        pixmap.draw_pixmap(
            path_bounds.origin.x.0 as i32 - margin as i32,
            path_bounds.origin.y.0 as i32 - margin as i32,
            blurred_pixmap.as_ref(),
            &paint,
            tiny_skia::Transform::identity(),
            mask,
        );
    }

    fn draw_monochrome_sprite(
        &self,
        pixmap: &mut tiny_skia::Pixmap,
        sprite: &crate::MonochromeSprite,
        target: &Bounds<ScaledPixels>,
    ) {
        let clip = self.clip(pixmap, &sprite.content_mask, target);
        if matches!(clip, Clip::Skip) {
            return;
        }
        if sprite.color.is_transparent() {
            return;
        }
        let Some((bytes, size)) = self.tile_pixels(&sprite.tile) else {
            return;
        };
        let color = hsla_to_color(sprite.color);
        let Some(tinted) = self.build_tinted_pixmap(
            &bytes,
            size,
            sprite.bounds,
            |rgba| {
                let alpha = ((rgba[0] as u32 * color.alpha() as u32) / 255) as u8;
                let straight =
                    tiny_skia::ColorU8::from_rgba(color.red(), color.green(), color.blue(), alpha);
                straight.premultiply()
            },
            |bytes, offset| {
                let alpha = bytes.get(offset).copied().unwrap_or(0);
                [alpha, alpha, alpha, alpha]
            },
        ) else {
            return;
        };
        let paint = tiny_skia::PixmapPaint::default();
        pixmap.draw_pixmap(
            sprite.bounds.origin.x.0 as i32,
            sprite.bounds.origin.y.0 as i32,
            tinted.as_ref(),
            &paint,
            tiny_skia::Transform::identity(),
            clip.as_mask(),
        );
    }

    fn draw_subpixel_sprite(
        &self,
        pixmap: &mut tiny_skia::Pixmap,
        sprite: &crate::SubpixelSprite,
        target: &Bounds<ScaledPixels>,
    ) {
        let clip = self.clip(pixmap, &sprite.content_mask, target);
        if matches!(clip, Clip::Skip) {
            return;
        }
        if sprite.color.is_transparent() {
            return;
        }
        let Some((bytes, size)) = self.tile_pixels(&sprite.tile) else {
            return;
        };
        let color = hsla_to_color(sprite.color);
        let Some(tinted) = self.build_tinted_pixmap(
            &bytes,
            size,
            sprite.bounds,
            |rgba| {
                // Subpixel masks carry per-channel coverage; approximate the
                // coverage as the channel luminance and tint it like a monochrome
                // glyph (subpixel AA is off in headless Linux anyway).
                let coverage = ((rgba[0] as u32 + rgba[1] as u32 + rgba[2] as u32) / 3) as u8;
                let alpha = ((coverage as u32 * color.alpha() as u32) / 255) as u8;
                let straight =
                    tiny_skia::ColorU8::from_rgba(color.red(), color.green(), color.blue(), alpha);
                straight.premultiply()
            },
            |bytes, offset| {
                let offset = offset * 4;
                [
                    bytes.get(offset).copied().unwrap_or(0),
                    bytes.get(offset + 1).copied().unwrap_or(0),
                    bytes.get(offset + 2).copied().unwrap_or(0),
                    bytes.get(offset + 3).copied().unwrap_or(0),
                ]
            },
        ) else {
            return;
        };
        let paint = tiny_skia::PixmapPaint::default();
        pixmap.draw_pixmap(
            sprite.bounds.origin.x.0 as i32,
            sprite.bounds.origin.y.0 as i32,
            tinted.as_ref(),
            &paint,
            tiny_skia::Transform::identity(),
            clip.as_mask(),
        );
    }

    fn draw_polychrome_sprite(
        &self,
        pixmap: &mut tiny_skia::Pixmap,
        sprite: &crate::PolychromeSprite,
        target: &Bounds<ScaledPixels>,
    ) {
        let clip = self.clip(pixmap, &sprite.content_mask, target);
        if matches!(clip, Clip::Skip) {
            return;
        }
        if sprite.opacity <= 0.0 {
            return;
        }
        let Some((bytes, size)) = self.tile_pixels(&sprite.tile) else {
            return;
        };
        let grayscale = sprite.grayscale == PaddedBool32::from(true);
        let opacity = sprite.opacity.clamp(0.0, 1.0);
        let Some(tinted) = self.build_tinted_pixmap(
            &bytes,
            size,
            sprite.bounds,
            |rgba| {
                let (mut r, mut g, mut b) = (rgba[0], rgba[1], rgba[2]);
                if grayscale {
                    let luma = ((r as u32 * 299 + g as u32 * 587 + b as u32 * 114) / 1000) as u8;
                    r = luma;
                    g = luma;
                    b = luma;
                }
                let alpha = (rgba[3] as f32 * opacity).round() as u8;
                let straight = tiny_skia::ColorU8::from_rgba(r, g, b, alpha);
                straight.premultiply()
            },
            |bytes, offset| {
                let offset = offset * 4;
                [
                    bytes.get(offset).copied().unwrap_or(0),
                    bytes.get(offset + 1).copied().unwrap_or(0),
                    bytes.get(offset + 2).copied().unwrap_or(0),
                    bytes.get(offset + 3).copied().unwrap_or(0),
                ]
            },
        ) else {
            return;
        };
        let paint = tiny_skia::PixmapPaint::default();
        pixmap.draw_pixmap(
            sprite.bounds.origin.x.0 as i32,
            sprite.bounds.origin.y.0 as i32,
            tinted.as_ref(),
            &paint,
            tiny_skia::Transform::identity(),
            clip.as_mask(),
        );
    }

    /// Builds a sprite pixmap scaled to `bounds`, sampling the source bytes with
    /// nearest-neighbour scaling. `map` turns one sampled `[u8; 4]` pixel into a
    /// premultiplied destination pixel; `sample` reads one source pixel.
    fn build_tinted_pixmap(
        &self,
        bytes: &[u8],
        source_size: Size<DevicePixels>,
        bounds: Bounds<ScaledPixels>,
        map: impl Fn([u8; 4]) -> tiny_skia::PremultipliedColorU8,
        sample: impl Fn(&[u8], usize) -> [u8; 4],
    ) -> Option<tiny_skia::Pixmap> {
        let src_w = source_size.width.0.max(1) as u32;
        let src_h = source_size.height.0.max(1) as u32;
        let dst_w = bounds.size.width.0.max(1.0) as u32;
        let dst_h = bounds.size.height.0.max(1.0) as u32;
        let mut result = tiny_skia::Pixmap::new(dst_w, dst_h)?;
        for y in 0..dst_h {
            let src_y = ((y as f32 / dst_h as f32) * src_h as f32) as u32 % src_h;
            for x in 0..dst_w {
                let src_x = ((x as f32 / dst_w as f32) * src_w as f32) as u32 % src_w;
                let offset = (src_y * src_w + src_x) as usize;
                let pixel = sample(bytes, offset);
                result.pixels_mut()[(y * dst_w + x) as usize] = map(pixel);
            }
        }
        Some(result)
    }

    fn tile_pixels(&self, tile: &AtlasTile) -> Option<(Vec<u8>, Size<DevicePixels>)> {
        self.atlas.tile_pixels(tile)
    }
}

impl PlatformHeadlessRenderer for SoftwareHeadlessRenderer {
    fn render_scene_to_image(
        &mut self,
        scene: &Scene,
        size: Size<DevicePixels>,
    ) -> Result<image::RgbaImage> {
        let pixmap = self.rasterize(scene, size)?;
        Ok(pixmap_to_rgba(&pixmap))
    }

    fn render_scene(&mut self, _scene: &Scene, _size: Size<DevicePixels>) -> Result<()> {
        // The software renderer rasterizes on demand in `render_scene_to_image`;
        // there is no offscreen target to submit to here, so presenting is a
        // no-op.
        Ok(())
    }

    fn sprite_atlas(&self) -> Arc<dyn PlatformAtlas> {
        self.atlas.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::SoftwareHeadlessRenderer;
    use crate::{
        AppContext, Context, HeadlessAppContext, NoopTextSystem, Render, Styled, Window, div, px,
        rgb, size,
    };
    use std::sync::Arc;

    struct ColoredView;

    impl Render for ColoredView {
        fn render(
            &mut self,
            _window: &mut Window,
            _cx: &mut Context<Self>,
        ) -> impl crate::IntoElement {
            div().size_full().bg(rgb(0xff_00_00))
        }
    }

    #[test]
    fn software_renderer_produces_opaque_pixels() {
        let mut cx =
            HeadlessAppContext::with_platform(Arc::new(NoopTextSystem), Arc::new(()), || {
                Some(Box::new(SoftwareHeadlessRenderer::new()))
            });

        let window = cx
            .open_window(size(px(100.), px(100.)), |_, cx| cx.new(|_| ColoredView))
            .expect("open headless window");
        cx.run_until_parked();

        let any_window = window.into();
        cx.update_window(any_window, |_, window, cx| window.draw(cx).clear(cx))
            .expect("draw the window");
        let image = cx
            .capture_screenshot(any_window)
            .expect("capture the rendered frame");

        let total = (image.width() * image.height()) as usize;
        let opaque = image.pixels().filter(|pixel| pixel.0[3] > 0).count();
        assert!(total > 0, "the captured image is empty");
        assert!(
            opaque * 2 > total,
            "the software renderer produced mostly transparent pixels ({opaque}/{total} opaque)"
        );

        // The view is a solid red quad, so the center pixel must be red: the
        // renderer has to rasterize the actual scene color, not just opaque
        // filler.
        let center = image.get_pixel(image.width() / 2, image.height() / 2);
        let [r, g, b, _] = center.0;
        assert!(
            r > 200 && g < 80 && b < 80,
            "expected a red center pixel, got rgba({r},{g},{b},_)"
        );
    }
}
