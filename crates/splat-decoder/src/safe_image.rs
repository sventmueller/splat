//! Untrusted image data, decoded in Rust. The image parsers of macOS have been the target of zero-click exploits,
//! so data from the web reaches them only as raw pixels or as a PDF written here.

#![forbid(unsafe_code)]

use std::sync::Arc;

use krilla::geom::{Rect, Size};
use krilla::page::PageSettings;
use krilla::{Document, SerializeSettings};
use krilla_svg::{FilterSettings, SurfaceExt, SvgSettings};

use super::protocol::{Decoded, Fit, MAX_BYTES, MAX_FILE_BYTES, MAX_SIDE};
use super::vimage;

/// Pixels an SVG filter may be rasterised to.
const MAX_PIXELS: f64 = 16_000_000.0;
/// The resolution at which krilla-svg draws a filter with one pixel per unit.
const POINTS_PER_INCH: f32 = 72.0;
/// Memory an image may decode to.
const MAX_DECODED_BYTES: u64 = 512 << 20;

/// SVG becomes a PDF; PNG, JPEG, GIF, WebP and BMP become the pixels `fit` asks for; anything else is refused.
pub fn decode(bytes: &[u8], fonts: Arc<usvg::fontdb::Database>, fit: Fit) -> Option<Decoded> {
    if bytes.len() > MAX_FILE_BYTES {
        return None;
    }
    if let Some(svg) = std::str::from_utf8(bytes).ok().filter(|t| t.contains("<svg")) {
        return svg_to_pdf(svg, fonts).map(Decoded::Pdf);
    }
    let mut reader = image::ImageReader::new(std::io::Cursor::new(bytes))
        .with_guessed_format()
        .ok()?;
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(MAX_SIDE);
    limits.max_image_height = Some(MAX_SIDE);
    limits.max_alloc = Some(MAX_DECODED_BYTES);
    reader.limits(limits);
    let mut decoder = reader.into_decoder().ok()?;
    // Cameras store photos unrotated and note the orientation in the EXIF data.
    let orientation =
        image::ImageDecoder::orientation(&mut decoder).unwrap_or(image::metadata::Orientation::NoTransforms);
    let mut image = image::DynamicImage::from_decoder(decoder).ok()?;
    image.apply_orientation(orientation);
    let natural = (image.width(), image.height());
    let (width, height) = fit.pixels(f64::from(natural.0), f64::from(natural.1));
    let alpha = image.color().has_alpha();
    let mut image = image.into_rgba8();
    if (width, height) != natural {
        image = vimage::scaled(image, width, height, alpha)?;
    }
    Some(Decoded::Rgba {
        width: image.width(),
        height: image.height(),
        pixels: image.into_raw(),
        natural,
    })
}

/// Converts an SVG without reading any file it references; embedded images may only be PNG or SVG, which are
/// decoded in Rust, while JPEG would pass through to the PDF and reach the system decoder.
pub fn svg_to_pdf(svg: &str, fonts: Arc<usvg::fontdb::Database>) -> Option<Vec<u8>> {
    convert(svg, fonts, true)
}

/// Converts a formula: characters outside MathJax's fonts become outlines like its own glyphs, so the PDF holds no
/// font for the system decoder to read.
pub fn formula_to_pdf(svg: &str, fonts: Arc<usvg::fontdb::Database>) -> Option<Vec<u8>> {
    convert(svg, fonts, false)
}

fn convert(svg: &str, fonts: Arc<usvg::fontdb::Database>, embed_text: bool) -> Option<Vec<u8>> {
    if svg.len() > MAX_BYTES {
        return None;
    }
    let tree = parse(svg, fonts)?;
    let settings = SvgSettings {
        embed_text,
        filter: FilterSettings {
            dpi: filter_scale(&tree)? * POINTS_PER_INCH,
            max_size: None,
        },
    };
    let size = Size::from_wh(tree.size().width(), tree.size().height())?;
    let mut document = Document::new_with(SerializeSettings {
        render_svg_glyph_fn: krilla_svg::render_svg_glyph,
        ..SerializeSettings::default()
    });
    let mut page = document.start_page_with(PageSettings::new(Rect::from_xywh(
        0.0,
        0.0,
        size.width(),
        size.height(),
    )?));
    let mut surface = page.surface();
    surface.draw_svg(&tree, size, settings)?;
    surface.finish();
    page.finish();
    document.finish().ok()
}

fn parse(svg: &str, fonts: Arc<usvg::fontdb::Database>) -> Option<usvg::Tree> {
    let fonts = usvg::FontdbResolver::new(move || fonts);
    let resolvers = usvg::Resolvers {
        font: &fonts,
        image_href: usvg::ImageHrefResolver {
            resolve_data: Box::new(|mime, data, options, resolvers| match mime {
                "image/png" => png_fits_in_memory(&data).then_some(usvg::ImageKind::PNG(data)),
                "image/svg+xml" => (usvg::ImageHrefResolver::default_data_resolver())(mime, data, options, resolvers),
                _ => None,
            }),
            resolve_string: Box::new(|_, _, _| None),
        },
    };
    usvg::Tree::from_str(svg, &usvg::Options::default(), &resolvers).ok()
}

/// krilla decodes an embedded PNG without a limit, and a few megabytes can unpack to many gigabytes.
fn png_fits_in_memory(png: &[u8]) -> bool {
    image::ImageReader::with_format(std::io::Cursor::new(png), image::ImageFormat::Png)
        .into_decoder()
        .is_ok_and(|decoder| image::ImageDecoder::total_bytes(&decoder) <= MAX_DECODED_BYTES)
}

/// krilla-svg rasterises filters over their whole region; a tiny SVG can declare a region of gigapixels. The scale is
/// lowered until the largest region fits, and an SVG that would need less than a twentieth is refused.
fn filter_scale(tree: &usvg::Tree) -> Option<f32> {
    fn largest(group: &usvg::Group, max: &mut f64) {
        let t = group.abs_transform();
        let area_scale = f64::from((t.sx * t.sy - t.kx * t.ky).abs()).max(1.0);
        for filter in group.filters() {
            let r = filter.rect();
            *max = max.max(f64::from(r.width()) * f64::from(r.height()) * area_scale);
        }
        for node in group.children() {
            if let usvg::Node::Group(g) = node {
                largest(g, max);
            }
            node.subroots(|g| largest(g, max));
        }
    }
    const DEFAULT: f64 = 1.5;
    let mut max = 0.0;
    largest(tree.root(), &mut max);
    let scale = if max > 0.0 {
        (MAX_PIXELS / max).sqrt().min(DEFAULT)
    } else {
        DEFAULT
    };
    #[expect(clippy::cast_possible_truncation, reason = "a scale between 0.05 and 1")]
    (scale >= 0.05).then_some(scale as f32)
}

#[cfg(test)]
mod tests {
    use super::super::protocol::{EXPORT_SIDE, SHOWN_SIDE};
    use super::*;

    fn fonts() -> Arc<usvg::fontdb::Database> {
        Arc::new(usvg::fontdb::Database::new())
    }

    #[test]
    fn svg_never_reads_local_files() {
        let dir = std::env::temp_dir().join(format!("splat-svg-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let png = dir.join("secret.png");
        let mut pixels = Vec::new();
        image::RgbaImage::new(2, 2)
            .write_to(&mut std::io::Cursor::new(&mut pixels), image::ImageFormat::Png)
            .unwrap();
        std::fs::write(&png, &pixels).unwrap();
        let svg = format!(
            r#"<svg xmlns="http://www.w3.org/2000/svg" xmlns:xlink="http://www.w3.org/1999/xlink" width="10" height="10"><image width="10" height="10" xlink:href="{}"/><image width="10" height="10" href="file://{}"/></svg>"#,
            png.display(),
            png.display()
        );
        let tree = parse(&svg, fonts()).unwrap();
        assert!(!tree.root().has_children(), "a local image was read");
        assert!(svg_to_pdf(&svg, fonts()).is_some());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn filter_bombs_stay_small() {
        let bomb = r#"<svg xmlns="http://www.w3.org/2000/svg" width="10" height="10"><filter id="f" filterUnits="userSpaceOnUse" x="0" y="0" width="4000" height="4000"><feGaussianBlur stdDeviation="50"/></filter><rect width="10" height="10" filter="url(#f)"/></svg>"#;
        let started = std::time::Instant::now();
        assert!(svg_to_pdf(bomb, fonts()).is_some());
        // Far more than it takes, which an unoptimized build under load needs as well.
        assert!(
            started.elapsed() < std::time::Duration::from_secs(60),
            "{:?}",
            started.elapsed()
        );
        let huge = bomb.replace("4000", "4000000");
        assert!(svg_to_pdf(&huge, fonts()).is_none());
    }

    /// A PNG that names its size and holds no pixels: what a decoder plans its memory from.
    fn png_claiming(side: u32) -> Vec<u8> {
        fn chunk(kind: &[u8; 4], data: &[u8]) -> Vec<u8> {
            let mut crc = !0u32;
            for byte in kind.iter().chain(data) {
                crc ^= u32::from(*byte);
                for _ in 0..8 {
                    crc = if crc & 1 == 1 {
                        (crc >> 1) ^ 0xEDB8_8320
                    } else {
                        crc >> 1
                    };
                }
            }
            let length = u32::try_from(data.len()).unwrap().to_be_bytes();
            [&length[..], kind, data, &(!crc).to_be_bytes()].concat()
        }
        const RGBA: [u8; 5] = [8, 6, 0, 0, 0];
        let header = [&side.to_be_bytes()[..], &side.to_be_bytes(), &RGBA].concat();
        [
            b"\x89PNG\r\n\x1a\n".to_vec(),
            chunk(b"IHDR", &header),
            chunk(b"IDAT", &[]),
            chunk(b"IEND", &[]),
        ]
        .concat()
    }

    fn holds_a_png(group: &usvg::Group) -> bool {
        group.children().iter().any(|node| match node {
            usvg::Node::Group(group) => holds_a_png(group),
            usvg::Node::Image(image) => match image.kind() {
                usvg::ImageKind::PNG(_) => true,
                usvg::ImageKind::SVG(tree) => holds_a_png(tree.root()),
                _ => false,
            },
            _ => false,
        })
    }

    fn data_url(mime: &str, bytes: &[u8]) -> String {
        let escaped: String = bytes.iter().map(|byte| format!("%{byte:02X}")).collect();
        format!("data:{mime},{escaped}")
    }

    #[test]
    fn an_embedded_png_too_large_to_decode_is_left_out() {
        let svg_with = |content: &str| {
            format!(r#"<svg xmlns="http://www.w3.org/2000/svg" width="10" height="10">{content}</svg>"#)
        };
        let image = |url: String| format!(r#"<image width="10" height="10" href="{url}"/>"#);
        let directly = |side| image(data_url("image/png", &png_claiming(side)));
        let nested = |side| image(data_url("image/svg+xml", svg_with(&directly(side)).as_bytes()));
        let drawn = |content: String| {
            let tree = parse(&svg_with(&content), fonts()).unwrap();
            holds_a_png(tree.root())
        };
        assert!(drawn(directly(2)), "a small image stays");
        assert!(!drawn(directly(16_384)), "a gigabyte of pixels");
        assert!(drawn(nested(2)), "a small image inside an embedded SVG stays");
        assert!(!drawn(nested(16_384)), "an embedded SVG is no way around the limit");
    }

    /// Recursing through this many levels would run out of stack and end the helper.
    #[test]
    fn extreme_nesting_is_refused() {
        let deep = format!(
            r#"<svg xmlns="http://www.w3.org/2000/svg" width="10" height="10">{}<rect width="1" height="1"/>{}</svg>"#,
            "<g>".repeat(100_000),
            "</g>".repeat(100_000)
        );
        assert!(svg_to_pdf(&deep, fonts()).is_none());
    }

    #[test]
    fn raster_images_decode_with_limits() {
        let mut png = Vec::new();
        image::RgbaImage::new(3, 2)
            .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
            .unwrap();
        assert!(matches!(
            decode(&png, fonts(), Fit::within(SHOWN_SIDE)),
            Some(Decoded::Rgba {
                width: 3,
                height: 2,
                ..
            })
        ));
        assert!(decode(b"%PDF-1.7 not an image", fonts(), Fit::within(SHOWN_SIDE)).is_none());
        let mut wide = Vec::new();
        image::RgbaImage::new(5000, 10)
            .write_to(&mut std::io::Cursor::new(&mut wide), image::ImageFormat::Png)
            .unwrap();
        assert!(matches!(
            decode(&wide, fonts(), Fit::within(EXPORT_SIDE)),
            Some(Decoded::Rgba {
                width: EXPORT_SIDE,
                height: 8,
                natural: (5000, 10),
                ..
            })
        ));
        assert!(matches!(
            decode(&wide, fonts(), Fit::within(500)),
            Some(Decoded::Rgba {
                width: 500,
                height: 1,
                natural: (5000, 10),
                ..
            })
        ));
        let mut portrait = Vec::new();
        image::RgbaImage::new(300, 400)
            .write_to(&mut std::io::Cursor::new(&mut portrait), image::ImageFormat::Png)
            .unwrap();
        let column = Fit {
            width: 150,
            height: 0,
            side: SHOWN_SIDE,
        };
        assert!(
            matches!(
                decode(&portrait, fonts(), column),
                Some(Decoded::Rgba {
                    width: 150,
                    height: 200,
                    natural: (300, 400),
                    ..
                })
            ),
            "as wide as asked, as high as that makes it"
        );
        // A PNG header claiming 100000 x 100000 pixels.
        let mut big = png.clone();
        big[16..20].copy_from_slice(&100_000u32.to_be_bytes());
        big[20..24].copy_from_slice(&100_000u32.to_be_bytes());
        assert!(decode(&big, fonts(), Fit::within(SHOWN_SIDE)).is_none());
    }

    #[test]
    fn a_picture_scaled_down_keeps_its_colours_in_every_pixel_format() {
        let scaled = |image: image::DynamicImage| {
            let mut png = Vec::new();
            image
                .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
                .unwrap();
            match decode(&png, fonts(), Fit::within(300)) {
                Some(Decoded::Rgba {
                    width: 300,
                    height: 2,
                    pixels,
                    natural: (3000, 20),
                }) => pixels,
                other => panic!("{:?}", other.map(|d| d.bytes())),
            }
        };
        let near = |pixels: &[u8], expected: [u8; 4]| {
            pixels
                .as_chunks::<4>()
                .0
                .iter()
                .all(|pixel| pixel.iter().zip(expected).all(|(&a, b)| a.abs_diff(b) <= 1))
        };
        use image::{DynamicImage as D, ImageBuffer, Luma, Rgb, Rgba};
        for (image, expected) in [
            (
                D::ImageLuma8(ImageBuffer::from_pixel(3000, 20, Luma([77]))),
                [77, 77, 77, 255],
            ),
            (
                D::ImageRgb8(ImageBuffer::from_pixel(3000, 20, Rgb([200, 100, 50]))),
                [200, 100, 50, 255],
            ),
            (
                D::ImageRgba8(ImageBuffer::from_pixel(3000, 20, Rgba([200, 100, 50, 128]))),
                [200, 100, 50, 128],
            ),
            (
                D::ImageRgba16(ImageBuffer::from_pixel(
                    3000,
                    20,
                    Rgba([51_400, 25_700, 12_850, 65_535]),
                )),
                [200, 100, 50, 255],
            ),
        ] {
            let color = image.color();
            assert!(near(&scaled(image), expected), "{color:?}");
        }
        let halves = D::ImageRgb8(ImageBuffer::from_fn(3000, 20, |x, _| {
            Rgb([if x < 1500 { 0 } else { 255 }; 3])
        }));
        let pixels = scaled(halves);
        assert!(near(&pixels[..4], [0, 0, 0, 255]) && near(&pixels[296 * 4..300 * 4], [255, 255, 255, 255]));
        let beside_transparent_black = D::ImageRgba8(ImageBuffer::from_fn(3000, 20, |x, _| {
            Rgba(if x < 1500 { [255; 4] } else { [0; 4] })
        }));
        let pixels = scaled(beside_transparent_black);
        let edge = pixels.as_chunks::<4>().0.iter().filter(|pixel| pixel[3] > 0);
        assert!(
            edge.clone().all(|pixel| pixel[..3].iter().all(|&c| c >= 250)),
            "no dark fringe: {:?}",
            edge.collect::<Vec<_>>()
        );
    }

    #[test]
    fn mathjax_like_svg_converts() {
        let svg = r##"<svg xmlns="http://www.w3.org/2000/svg" xmlns:xlink="http://www.w3.org/1999/xlink" width="40" height="20" viewBox="0 -750 1000 1000" color="#1D1D1F"><defs><path id="g" d="M10 10L500 10L500 -500Z"/></defs><g fill="currentColor"><use xlink:href="#g"/></g></svg>"##;
        let pdf = svg_to_pdf(svg, Arc::new(usvg::fontdb::Database::new())).expect("pdf");
        assert!(pdf.starts_with(b"%PDF"));
    }
}
