//! Window-local zoom never changes the full screenshot or its coordinate frame.
use super::{Bounds, ComputerError};
use base64::Engine;
use lingxi_core::host::computer_control::computer_image_dimensions;
use objc2_core_foundation::{CGPoint, CGRect, CGSize};
use objc2_core_graphics::{
    CGBitmapContextCreate, CGBitmapContextCreateImage, CGColorSpace, CGContext, CGImage,
    CGImageAlphaInfo, CGInterpolationQuality,
};
use serde_json::{json, Value};

#[derive(Clone, Copy)]
pub(super) struct WindowZoom {
    region: Bounds,
    scale: f64,
}

#[derive(Debug, PartialEq)]
struct Crop {
    source: [u32; 4],
    output: (u32, u32),
}

impl WindowZoom {
    pub(super) fn parse(input: &Value) -> Result<Self, ComputerError> {
        let region = &input["region"];
        let number = |name: &str| region[name].as_f64().unwrap_or(f64::NAN);
        let region = Bounds::new(number("x"), number("y"), number("w"), number("h"))
            .filter(|r| r.x >= 0. && r.y >= 0.)
            .ok_or_else(|| ComputerError::Other("invalid window zoom region".into()))?;
        let scale = match input.get("scale") {
            None => 1.,
            Some(value) => value
                .as_f64()
                .filter(|value| (0.1..=1.).contains(value))
                .ok_or_else(|| ComputerError::Other("invalid window zoom scale".into()))?,
        };
        Ok(Self { region, scale })
    }

    // 2.1.347 appScopedZoomWindowMethod uses the actual pixel-to-point ratio
    // on each axis. Intersect before integral expansion, then clip once more.
    fn crop(self, bounds: Bounds, pixels: (u32, u32)) -> Option<Crop> {
        let axis = |start: f64, span: f64, points: f64, max: u32| {
            let ratio = f64::from(max) / points;
            let start = start * ratio;
            let end = (start + span * ratio).min(f64::from(max));
            if !start.is_finite() || end <= start {
                return None;
            }
            let first = start.floor() as u32;
            Some((first, (end.ceil() as u32).checked_sub(first)?))
        };
        let r = self.region;
        let (x, w) = axis(r.x, r.w, bounds.w, pixels.0)?;
        let (y, h) = axis(r.y, r.h, bounds.h, pixels.1)?;
        let (width, height) = computer_image_dimensions(w, h);
        let scale = |v: u32| (f64::from(v) * self.scale).round().max(1.) as u32;
        Some(Crop {
            source: [x, y, w, h],
            output: (scale(width), scale(height)),
        })
    }

    pub(super) fn render(self, bounds: Bounds, image: &CGImage) -> Result<Value, ComputerError> {
        let pixels = (
            CGImage::width(Some(image)) as u32,
            CGImage::height(Some(image)) as u32,
        );
        let Some(Crop {
            source: [x, y, w, h],
            output: (width, height),
        }) = self.crop(bounds, pixels)
        else {
            return Ok(Value::Null);
        };
        let rect = |x: u32, y: u32, w: u32, h: u32| {
            CGRect::new(
                CGPoint::new(f64::from(x), f64::from(y)),
                CGSize::new(f64::from(w), f64::from(h)),
            )
        };
        let cropped = CGImage::with_image_in_rect(Some(image), rect(x, y, w, h))
            .ok_or_else(|| ComputerError::Other("window zoom crop failed".into()))?;
        let space = CGImage::color_space(Some(&cropped))
            .or_else(CGColorSpace::new_device_rgb)
            .ok_or_else(|| ComputerError::Other("window zoom color space unavailable".into()))?;
        // SAFETY: CoreGraphics owns the storage when data is null. Output
        // dimensions are bounded by the shared image budget before allocation.
        let context = unsafe {
            CGBitmapContextCreate(
                std::ptr::null_mut(),
                width as usize,
                height as usize,
                8,
                0,
                Some(&space),
                CGImageAlphaInfo::PremultipliedLast.0,
            )
        }
        .ok_or_else(|| ComputerError::Other("window zoom context unavailable".into()))?;
        CGContext::set_interpolation_quality(Some(&context), CGInterpolationQuality::High);
        CGContext::draw_image(Some(&context), rect(0, 0, width, height), Some(&cropped));
        let rendered = CGBitmapContextCreateImage(Some(&context))
            .ok_or_else(|| ComputerError::Other("window zoom render failed".into()))?;
        let bytes = super::super::jpeg::encode_window_cgimage(&rendered, 0.75)?;
        Ok(json!({"base64":base64::engine::general_purpose::STANDARD.encode(bytes)}))
    }

    pub(super) fn render_masked(
        self,
        bounds: Bounds,
        image: &image::RgbaImage,
    ) -> Result<Value, ComputerError> {
        let Some(Crop {
            source: [x, y, w, h],
            output: (width, height),
        }) = self.crop(bounds, image.dimensions())
        else {
            return Ok(Value::Null);
        };
        let cropped = image::imageops::crop_imm(image, x, y, w, h);
        let rendered = image::imageops::resize(
            &*cropped,
            width,
            height,
            image::imageops::FilterType::Lanczos3,
        );
        let png = super::super::encode_png(rendered)?;
        let bytes = super::super::jpeg::encode_png_with_quality(&png, 0.75)?;
        Ok(json!({"base64":base64::engine::general_purpose::STANDARD.encode(bytes)}))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "requires LINGXI_COMPUTER_JPEG_REFERENCE_DIR from the independent Swift encoder"]
    fn window_zoom_matches_independent_swift_appkit_bytes() {
        let root = std::env::var_os("LINGXI_COMPUTER_JPEG_REFERENCE_DIR")
            .expect("supply independent reference directory");
        let mut cases = 0;
        for path in std::fs::read_dir(root)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|path| path.extension().is_some_and(|extension| extension == "png"))
        {
            let png = std::fs::read(&path).unwrap();
            let expected = std::fs::read(path.with_extension("zoom.jpg")).unwrap();
            let result = crate::macos::jpeg::with_fixture_image(&png, |image| {
                // Simulate a 2x backing store with an off-origin window. The
                // independent Swift encoder receives the region in pixels.
                let w = CGImage::width(Some(image)) as f64 / 2.;
                let h = CGImage::height(Some(image)) as f64 / 2.;
                let bounds = Bounds::new(120., -30., w, h).unwrap();
                let zoom = WindowZoom::parse(&json!({"region":{
                   "x":w/4.,"y":h/8.,"w":(w*7./16.).min(256.),"h":(h/2.).min(256.)
                },"scale":0.65}))
                .unwrap();
                zoom.render(bounds, image).unwrap()
            });
            let bytes = base64::engine::general_purpose::STANDARD
                .decode(result["base64"].as_str().unwrap())
                .unwrap();
            assert_eq!(
                bytes,
                expected,
                "window zoom JPEG mismatch for {}",
                path.display()
            );
            cases += 1;
        }
        assert!(cases >= 8, "supply the eight synthetic inputs");
    }

    #[test]
    fn backing_store_and_masked_paths_emit_the_same_jpeg_geometry() {
        let bounds = Bounds::new(-100., 80., 80., 60.).unwrap();
        let args = json!({"region":{"x":4.5,"y":8.25,"w":31.25,"h":15.5},"scale":0.5});
        let zoom = WindowZoom::parse(&args).unwrap();
        let space = CGColorSpace::new_device_rgb().unwrap();
        // SAFETY: CoreGraphics allocates and frees this small synthetic bitmap.
        let bitmap = unsafe {
            CGBitmapContextCreate(
                std::ptr::null_mut(),
                160,
                120,
                8,
                0,
                Some(&space),
                CGImageAlphaInfo::PremultipliedLast.0,
            )
        }
        .unwrap();
        let backing = CGBitmapContextCreateImage(Some(&bitmap)).unwrap();
        let masked = image::RgbaImage::from_pixel(160, 120, image::Rgba([48, 48, 48, 255]));
        for result in [
            zoom.render(bounds, &backing),
            zoom.render_masked(bounds, &masked),
        ] {
            let result = result.unwrap();
            let bytes = base64::engine::general_purpose::STANDARD
                .decode(result["base64"].as_str().unwrap())
                .unwrap();
            let image =
                image::load_from_memory_with_format(&bytes, image::ImageFormat::Jpeg).unwrap();
            assert_eq!((image.width(), image.height()), (32, 16));
        }
    }

    #[test]
    fn zoom_uses_physical_pixels_and_clips_before_sizing() {
        let bounds = Bounds::new(-520., 90., 100., 60.).unwrap();
        let zoom = WindowZoom::parse(
            &json!({"region":{"x":9.25,"y":11.75,"w":20.5,"h":20.5},"scale":0.5}),
        )
        .unwrap();
        assert_eq!(
            zoom.crop(bounds, (200, 60)),
            Some(Crop {
                source: [18, 11, 42, 22],
                output: (21, 11)
            })
        );
        assert_eq!(
            zoom.crop(bounds, (200, 120)),
            Some(Crop {
                source: [18, 23, 42, 42],
                output: (21, 21)
            })
        );
        let smaller = Bounds::new(0., 0., 20., 20.).unwrap();
        assert_eq!(
            zoom.crop(smaller, (40, 40)),
            Some(Crop {
                source: [18, 23, 22, 17],
                output: (11, 9)
            })
        );
        assert!(zoom
            .crop(Bounds::new(0., 0., 8., 8.).unwrap(), (16, 16))
            .is_none());
    }

    #[test]
    fn zoom_budget_precedes_requested_scale_and_invalid_regions_fail() {
        let bounds = Bounds::new(0., 0., 2000., 500.).unwrap();
        let mut args = json!({"region":{"x":0,"y":0,"w":2000,"h":500},"scale":0.5});
        assert_eq!(
            WindowZoom::parse(&args)
                .unwrap()
                .crop(bounds, (4000, 1000))
                .unwrap()
                .output,
            (784, 196)
        );
        for scale in [json!(0), json!(0.09), json!(1.01), json!("1")] {
            args["scale"] = scale;
            assert!(WindowZoom::parse(&args).is_err());
        }
        for region in [
            json!({}),
            json!({"x":0,"y":0,"w":0,"h":4}),
            json!({"x":-1,"y":0,"w":1,"h":1}),
        ] {
            assert!(WindowZoom::parse(&json!({"region":region})).is_err());
        }
    }
}
