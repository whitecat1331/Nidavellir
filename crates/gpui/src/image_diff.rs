//! Image diffing and snapshot assertion for GPUI visual-regression tests.
//!
//! `diff_images` turns two [`image::RgbaImage`]s into a `mismatch_ratio`, the
//! bounding boxes of the changed regions, and a diff image where changed pixels
//! are highlighted. `assert_image_snapshot` (and the `assert_image_snapshot!`
//! macro) is the test-facing helper that captures a window, compares it against
//! a checked-in golden, and fails with those same details.

use anyhow::{Context as _, Result, bail};
use image::RgbaImage;
use std::path::Path;

/// A bounding box (in pixel coordinates) of a connected region of changed pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChangedRegion {
    /// Left edge, inclusive.
    pub x: i32,
    /// Top edge, inclusive.
    pub y: i32,
    /// Width in pixels.
    pub width: u32,
    /// Height in pixels.
    pub height: u32,
}

/// The result of diffing a baseline image against a freshly captured one.
#[derive(Debug)]
pub struct ImageDiff {
    /// Fraction of pixels that differ beyond the tolerance, in `0.0..=1.0`.
    pub mismatch_ratio: f64,
    /// Bounding boxes of connected changed regions, largest first.
    pub regions: Vec<ChangedRegion>,
    /// A copy of the current image with changed pixels highlighted in red.
    pub diff_image: RgbaImage,
}

/// Diffs `current` against `baseline` with the given per-channel tolerance.
///
/// A pixel is "changed" when any of its RGBA channels differ from the baseline
/// by more than `tolerance` (an absolute `u8` difference). Images of different
/// dimensions are always a full mismatch.
pub fn diff_images(baseline: &RgbaImage, current: &RgbaImage, tolerance: u8) -> ImageDiff {
    let (width, height) = (current.width(), current.height());
    if (width, height) != (baseline.width(), baseline.height()) {
        let mut diff_pixels = Vec::with_capacity((width as usize) * (height as usize) * 4);
        for _ in 0..(width as usize) * (height as usize) {
            diff_pixels.extend_from_slice(&[255, 0, 0, 255]);
        }
        return ImageDiff {
            mismatch_ratio: 1.0,
            regions: vec![ChangedRegion {
                x: 0,
                y: 0,
                width,
                height,
            }],
            diff_image: RgbaImage::from_raw(width, height, diff_pixels)
                .expect("image dimensions are non-zero"),
        };
    }

    let total = (width as usize) * (height as usize);
    let mut changed = vec![false; total];
    let mut changed_count = 0usize;
    for (index, (base, curr)) in baseline.pixels().zip(current.pixels()).enumerate() {
        let differs = base
            .0
            .iter()
            .zip(curr.0.iter())
            .any(|(base_channel, curr_channel)| {
                base_channel.abs_diff(*curr_channel) > tolerance
            });
        if differs {
            changed[index] = true;
            changed_count += 1;
        }
    }

    let regions = changed_regions(&changed, width, height);
    let diff_image = build_diff_image(baseline, &changed, width, height);

    ImageDiff {
        mismatch_ratio: changed_count as f64 / total as f64,
        regions,
        diff_image,
    }
}

fn build_diff_image(
    baseline: &RgbaImage,
    changed: &[bool],
    width: u32,
    height: u32,
) -> RgbaImage {
    let mut out = Vec::with_capacity(changed.len() * 4);
    for (index, baseline_pixel) in baseline.pixels().enumerate() {
        if changed[index] {
            out.extend_from_slice(&[255, 0, 0, 255]);
        } else {
            out.extend_from_slice(&baseline_pixel.0);
        }
    }
    RgbaImage::from_raw(width, height, out).expect("image dimensions are non-zero")
}

/// Labels connected changed regions (4-connectivity) and returns their
/// bounding boxes, largest first.
fn changed_regions(changed: &[bool], width: u32, height: u32) -> Vec<ChangedRegion> {
    let width_usize = width as usize;
    let mut visited = vec![false; changed.len()];
    let mut regions = Vec::new();

    for start in 0..changed.len() {
        if !changed[start] || visited[start] {
            continue;
        }

        let (mut min_x, mut max_x, mut min_y, mut max_y) = (
            (start % width_usize) as i32,
            (start % width_usize) as i32,
            (start / width_usize) as i32,
            (start / width_usize) as i32,
        );
        let mut stack = vec![start];
        visited[start] = true;

        while let Some(index) = stack.pop() {
            let x = (index % width_usize) as i32;
            let y = (index / width_usize) as i32;
            min_x = min_x.min(x);
            max_x = max_x.max(x);
            min_y = min_y.min(y);
            max_y = max_y.max(y);

            for (nx, ny) in [(x - 1, y), (x + 1, y), (x, y - 1), (x, y + 1)] {
                if nx < 0 || ny < 0 || nx >= width as i32 || ny >= height as i32 {
                    continue;
                }
                let neighbor = (ny as usize) * width_usize + nx as usize;
                if changed[neighbor] && !visited[neighbor] {
                    visited[neighbor] = true;
                    stack.push(neighbor);
                }
            }
        }

        regions.push(ChangedRegion {
            x: min_x,
            y: min_y,
            width: (max_x - min_x + 1) as u32,
            height: (max_y - min_y + 1) as u32,
        });
    }

    regions.sort_by(|a, b| {
        (b.width as usize * b.height as usize).cmp(&(a.width as usize * a.height as usize))
    });
    regions.truncate(64);
    regions
}

/// Asserts `current` matches the golden PNG at `golden_path` with the given
/// per-channel tolerance. On mismatch, writes the fresh capture, a diff image,
/// and returns an error carrying the `mismatch_ratio` and region count.
///
/// Set `GPUI_SNAPSHOT_UPDATE=1` to overwrite the golden instead of asserting;
/// the golden update itself is a reviewable git change, never an auto-pass.
pub fn assert_image_snapshot(current: &RgbaImage, golden_path: &Path, tolerance: u8) -> Result<()> {
    let update = std::env::var("GPUI_SNAPSHOT_UPDATE").is_ok_and(|value| value == "1");
    if update {
        let parent = golden_path
            .parent()
            .context("golden path has no parent directory")?;
        std::fs::create_dir_all(parent)?;
        current.save(golden_path)?;
        return Ok(());
    }

    let baseline = image::open(golden_path)
        .with_context(|| format!("opening golden snapshot {}", golden_path.display()))?
        .to_rgba8();
    let diff = diff_images(&baseline, current, tolerance);

    if diff.mismatch_ratio > 0.0 {
        let dir = golden_path.parent().unwrap_or_else(|| Path::new("."));
        std::fs::create_dir_all(dir)?;
        let stem = golden_path
            .file_stem()
            .and_then(|stem| stem.to_str())
            .unwrap_or("snapshot");
        current.save(dir.join(format!("{stem}.new.png")))?;
        diff.diff_image.save(dir.join(format!("{stem}.diff.png")))?;
        bail!(
            "snapshot {} mismatch: mismatch_ratio {:.6}, {} changed region(s); \
             wrote {}.new.png and {}.diff.png",
            golden_path.display(),
            diff.mismatch_ratio,
            diff.regions.len(),
            stem,
            stem,
        );
    }

    Ok(())
}

/// Captures the window behind `$cx` and asserts it matches the checked-in
/// golden at `<crate>/snapshots/<name>.png`.
///
/// The golden directory is resolved relative to the *calling* crate's
/// `CARGO_MANIFEST_DIR`, so each crate owns its snapshots. An optional
/// per-channel `tolerance` (a `u8`) can be passed as a third argument.
#[macro_export]
macro_rules! assert_image_snapshot {
    ($cx:expr, $name:expr) => {
        $crate::assert_image_snapshot!($cx, $name, 0)
    };
    ($cx:expr, $name:expr, $tolerance:expr) => {{
        let current = $cx
            .capture_screenshot()
            .expect("capturing a screenshot for an image snapshot");
        let golden_path = ::std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("snapshots")
            .join($name);
        $crate::assert_image_snapshot(&current, &golden_path, $tolerance)
            .expect("image snapshot assertion failed");
    }};
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::Styled;
    use image::Rgba;

    fn rgba(r: u8, g: u8, b: u8, a: u8) -> Rgba<u8> {
        Rgba([r, g, b, a])
    }

    fn solid_image(width: u32, height: u32, pixel: Rgba<u8>) -> RgbaImage {
        RgbaImage::from_pixel(width, height, pixel)
    }

    struct ColoredView;

    impl gpui::Render for ColoredView {
        fn render(
            &mut self,
            _window: &mut gpui::Window,
            _cx: &mut gpui::Context<Self>,
        ) -> impl gpui::IntoElement {
            gpui::div().size_full().bg(gpui::rgb(0xff_00_00))
        }
    }

    #[test]
    fn identical_images_have_no_mismatch() {
        let baseline = solid_image(4, 4, rgba(255, 0, 0, 255));
        let current = solid_image(4, 4, rgba(255, 0, 0, 255));
        let diff = diff_images(&baseline, &current, 0);
        assert_eq!(diff.mismatch_ratio, 0.0);
        assert!(diff.regions.is_empty());
    }

    #[test]
    fn single_changed_pixel_is_reported() {
        let mut baseline = solid_image(4, 4, rgba(0, 0, 0, 255));
        let mut current = baseline.clone();
        current.put_pixel(2, 1, rgba(255, 255, 255, 255));
        let diff = diff_images(&baseline, &current, 0);
        assert_eq!(diff.mismatch_ratio, 1.0 / 16.0);
        assert_eq!(diff.regions.len(), 1);
        assert_eq!(
            diff.regions[0],
            ChangedRegion {
                x: 2,
                y: 1,
                width: 1,
                height: 1
            }
        );
        // The changed pixel is highlighted red in the diff image.
        assert_eq!(diff.diff_image.get_pixel(2, 1), &rgba(255, 0, 0, 255));
        assert_eq!(diff.diff_image.get_pixel(0, 0), &rgba(0, 0, 0, 255));
    }

    #[test]
    fn tolerance_masks_small_differences() {
        let baseline = solid_image(4, 4, rgba(100, 100, 100, 255));
        let mut current = baseline.clone();
        current.put_pixel(0, 0, rgba(105, 100, 100, 255));
        let strict = diff_images(&baseline, &current, 0);
        assert_eq!(strict.mismatch_ratio, 1.0 / 16.0);
        let tolerant = diff_images(&baseline, &current, 5);
        assert_eq!(tolerant.mismatch_ratio, 0.0);
        assert!(tolerant.regions.is_empty());
    }

    #[test]
    fn size_mismatch_is_a_full_mismatch() {
        let baseline = solid_image(4, 4, rgba(0, 0, 0, 255));
        let current = solid_image(3, 4, rgba(0, 0, 0, 255));
        let diff = diff_images(&baseline, &current, 0);
        assert_eq!(diff.mismatch_ratio, 1.0);
        assert_eq!(diff.regions.len(), 1);
    }

    #[test]
    fn assert_image_snapshot_round_trips_and_reports_mismatch() {
        let dir = std::env::temp_dir().join(format!(
            "gpui-image-diff-{}-{}",
            std::process::id(),
            "roundtrip"
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let golden = dir.join("roundtrip.png");
        let image = solid_image(4, 4, rgba(10, 20, 30, 255));
        image.save(&golden).unwrap();

        assert_image_snapshot(&image, &golden, 0).expect("identical image should match");

        let mut perturbed = image.clone();
        perturbed.put_pixel(0, 0, rgba(99, 99, 99, 255));
        let err = assert_image_snapshot(&perturbed, &golden, 0)
            .expect_err("perturbed image should mismatch");
        assert!(err.to_string().contains("mismatch_ratio"));
        assert!(dir.join("roundtrip.new.png").exists());
        assert!(dir.join("roundtrip.diff.png").exists());

        std::fs::remove_dir_all(&dir).ok();
    }

    #[gpui::test]
    fn capture_screenshot_renders_the_view(cx: &mut gpui::TestAppContext) {
        let window = cx.open_window(gpui::size(gpui::px(100.), gpui::px(100.)), |_, _| {
            ColoredView
        });
        let mut cx = gpui::VisualTestContext::from_window(window.into(), cx);
        cx.run_until_parked();
        cx.update(|window, cx| window.draw(cx).clear(cx));

        let image = cx.capture_screenshot().expect("capture the rendered view");
        let expected = RgbaImage::from_pixel(image.width(), image.height(), rgba(255, 0, 0, 255));
        let diff = diff_images(&expected, &image, 0);
        assert_eq!(
            diff.mismatch_ratio, 0.0,
            "captured view differs from a solid red quad ({} regions)",
            diff.regions.len()
        );
    }
}
