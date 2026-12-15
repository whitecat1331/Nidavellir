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

use crate::{
    AtlasKey, AtlasTextureId, AtlasTextureKind, AtlasTile, Bounds, DevicePixels, PlatformAtlas,
    PlatformHeadlessRenderer, Point, Scene, Size, TileId,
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
        state
            .pixels
            .insert(tile_id, RetainedTile { pixels: pixels.into_owned(), size });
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
}

impl PlatformHeadlessRenderer for SoftwareHeadlessRenderer {
    fn render_scene_to_image(
        &mut self,
        _scene: &Scene,
        size: Size<DevicePixels>,
    ) -> Result<image::RgbaImage> {
        // TODO(gpui-visual-regression): rasterize the scene. For now this
        // produces a valid (transparent) image of the right size so the
        // wiring compiles and the capture path is exercised end to end.
        let pixmap = tiny_skia::Pixmap::new(size.width.0 as u32, size.height.0 as u32)
            .context("allocating the software render target")?;
        Ok(image::RgbaImage::from_raw(
            pixmap.width(),
            pixmap.height(),
            pixmap.data().to_vec(),
        )
        .context("packing the software render target into an image")?)
    }

    fn render_scene(&mut self, _scene: &Scene, _size: Size<DevicePixels>) -> Result<()> {
        Ok(())
    }

    fn sprite_atlas(&self) -> Arc<dyn PlatformAtlas> {
        self.atlas.clone()
    }
}
