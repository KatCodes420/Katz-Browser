use std::{error::Error, fmt, io::Cursor};

use image::{GenericImageView, ImageFormat, ImageReader, Limits};

pub const MAX_ENCODED_IMAGE_BYTES: usize = 8 * 1024 * 1024;
pub const MAX_IMAGE_DIMENSION: u32 = 8192;
pub const MAX_DECODED_IMAGE_PIXELS: u64 = 16_777_216;
const MAX_DECODER_ALLOCATION_BYTES: u64 = 64 * 1024 * 1024;

/// A decoded image stored as tightly packed RGBA8 pixels.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ImageBitmap {
    width: u32,
    height: u32,
    rgba: Box<[u8]>,
}

impl ImageBitmap {
    pub fn width(&self) -> u32 {
        self.width
    }

    pub fn height(&self) -> u32 {
        self.height
    }

    /// Return the image's tightly packed RGBA8 pixel data.
    pub fn rgba_bytes(&self) -> &[u8] {
        &self.rgba
    }

    /// Construct an image from tightly packed RGBA8 pixel data.
    ///
    /// Dimensions and buffer size use the same bounds as decoded images.
    pub fn from_rgba8(width: u32, height: u32, rgba: Vec<u8>) -> Result<Self, ImageDecodeError> {
        let pixel_count = validate_dimensions(width, height)?;
        let expected = usize::try_from(pixel_count * 4)
            .map_err(|_| ImageDecodeError::ImageDimensionsTooLarge { width, height })?;

        if rgba.len() != expected {
            return Err(ImageDecodeError::DecodedBufferLengthMismatch {
                expected,
                actual: rgba.len(),
            });
        }

        Ok(Self {
            width,
            height,
            rgba: rgba.into_boxed_slice(),
        })
    }

    /// Read one pixel as red, green, blue, alpha.
    pub fn pixel_at(&self, x: u32, y: u32) -> Option<[u8; 4]> {
        if x >= self.width || y >= self.height {
            return None;
        }

        let pixel_index = u64::from(y)
            .checked_mul(u64::from(self.width))?
            .checked_add(u64::from(x))?;

        let byte_index = usize::try_from(pixel_index.checked_mul(4)?).ok()?;
        let end = byte_index.checked_add(4)?;
        let pixel = self.rgba.get(byte_index..end)?;

        Some([pixel[0], pixel[1], pixel[2], pixel[3]])
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ImageDecodeError {
    EmptyInput,
    EncodedDataTooLarge { limit: usize },
    UnsupportedFormat,
    InvalidDimensions,
    ImageDimensionsTooLarge { width: u32, height: u32 },
    Decode(String),
    DecodedBufferLengthMismatch { expected: usize, actual: usize },
}

impl fmt::Display for ImageDecodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EmptyInput => write!(f, "image data is empty"),
            Self::EncodedDataTooLarge { limit } => {
                write!(f, "encoded image exceeds the {limit}-byte limit")
            }
            Self::UnsupportedFormat => {
                write!(f, "only PNG, JPEG, WebP, and SVG images are supported")
            }
            Self::InvalidDimensions => {
                write!(f, "image dimensions must be nonzero")
            }
            Self::ImageDimensionsTooLarge { width, height } => write!(
                f,
                "image dimensions {width}x{height} exceed the configured limits"
            ),
            Self::Decode(message) => write!(f, "image decoding failed: {message}"),
            Self::DecodedBufferLengthMismatch { expected, actual } => write!(
                f,
                "decoded image buffer has {actual} bytes; expected {expected}"
            ),
        }
    }
}

impl Error for ImageDecodeError {}

fn validate_dimensions(width: u32, height: u32) -> Result<u64, ImageDecodeError> {
    if width == 0 || height == 0 {
        return Err(ImageDecodeError::InvalidDimensions);
    }

    if width > MAX_IMAGE_DIMENSION || height > MAX_IMAGE_DIMENSION {
        return Err(ImageDecodeError::ImageDimensionsTooLarge { width, height });
    }

    let pixel_count = u64::from(width)
        .checked_mul(u64::from(height))
        .ok_or(ImageDecodeError::ImageDimensionsTooLarge { width, height })?;

    if pixel_count > MAX_DECODED_IMAGE_PIXELS {
        return Err(ImageDecodeError::ImageDimensionsTooLarge { width, height });
    }

    Ok(pixel_count)
}

/// Parse and rasterize an SVG using a bounded, isolated resource policy.
fn decode_svg(bytes: &[u8]) -> Result<ImageBitmap, ImageDecodeError> {
    // Never allow SVG image references to read local files or load remote URLs.
    let mut options = resvg::usvg::Options {
        resources_dir: None,
        font_family: "DejaVu Sans".to_owned(),
        image_href_resolver: resvg::usvg::ImageHrefResolver {
            resolve_data: Box::new(|_, _, _| None),
            resolve_string: Box::new(|_, _| None),
        },
        ..Default::default()
    };

    // Use only the bundled font. Do not scan system font directories or load
    // font resources referenced by the SVG.
    let font_db = options.fontdb_mut();
    font_db.load_font_data(include_bytes!("../assets/DejaVuSans.ttf").to_vec());
    font_db.load_font_data(include_bytes!("../assets/DejaVuSans-Bold.ttf").to_vec());
    font_db.load_font_data(include_bytes!("../assets/DejaVuSans-Oblique.ttf").to_vec());
    font_db.load_font_data(include_bytes!("../assets/DejaVuSans-BoldOblique.ttf").to_vec());
    font_db.set_sans_serif_family("DejaVu Sans");
    font_db.set_serif_family("DejaVu Sans");
    font_db.set_monospace_family("DejaVu Sans");

    let tree = resvg::usvg::Tree::from_data_nested(bytes, &options)
        .map_err(|error| ImageDecodeError::Decode(format!("SVG parsing failed: {error:?}")))?;

    let svg_size = tree.size();
    let raw_width = svg_size.width();
    let raw_height = svg_size.height();

    if !raw_width.is_finite() || !raw_height.is_finite() || raw_width <= 0.0 || raw_height <= 0.0 {
        return Err(ImageDecodeError::InvalidDimensions);
    }

    let rounded_width = raw_width.round().max(1.0);
    let rounded_height = raw_height.round().max(1.0);

    if rounded_width > MAX_IMAGE_DIMENSION as f32 || rounded_height > MAX_IMAGE_DIMENSION as f32 {
        return Err(ImageDecodeError::ImageDimensionsTooLarge {
            width: rounded_width.min(u32::MAX as f32) as u32,
            height: rounded_height.min(u32::MAX as f32) as u32,
        });
    }

    let width = rounded_width as u32;
    let height = rounded_height as u32;
    let pixel_count = validate_dimensions(width, height)?;

    let expected_bytes = pixel_count
        .checked_mul(4)
        .and_then(|length| usize::try_from(length).ok())
        .ok_or(ImageDecodeError::ImageDimensionsTooLarge { width, height })?;

    let mut pixmap = resvg::tiny_skia::Pixmap::new(width, height).ok_or_else(|| {
        ImageDecodeError::Decode("could not allocate SVG raster buffer".to_owned())
    })?;

    resvg::render(
        &tree,
        resvg::tiny_skia::Transform::default(),
        &mut pixmap.as_mut(),
    );

    // tiny-skia stores premultiplied pixels; Katz ImageBitmap uses straight RGBA.
    let rgba = pixmap.take_demultiplied();

    if rgba.len() != expected_bytes {
        return Err(ImageDecodeError::DecodedBufferLengthMismatch {
            expected: expected_bytes,
            actual: rgba.len(),
        });
    }

    Ok(ImageBitmap {
        width,
        height,
        rgba: rgba.into_boxed_slice(),
    })
}

/// Decode PNG, JPEG, WebP, or static SVG bytes into a bounded RGBA8 bitmap.
///
/// Format is detected from the encoded bytes rather than the filename or
/// response Content-Type. Dimensions are checked before full decoding.
/// SVG external and embedded image references are deliberately disabled.
pub fn decode_image(bytes: &[u8]) -> Result<ImageBitmap, ImageDecodeError> {
    if bytes.is_empty() {
        return Err(ImageDecodeError::EmptyInput);
    }

    if bytes.len() > MAX_ENCODED_IMAGE_BYTES {
        return Err(ImageDecodeError::EncodedDataTooLarge {
            limit: MAX_ENCODED_IMAGE_BYTES,
        });
    }

    if bytes
        .iter()
        .copied()
        .find(|byte| !byte.is_ascii_whitespace())
        == Some(b'<')
        || bytes.starts_with(&[0xEF, 0xBB, 0xBF])
    {
        return decode_svg(bytes);
    }

    let reader = ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .map_err(|error| ImageDecodeError::Decode(error.to_string()))?;

    match reader.format() {
        Some(ImageFormat::Png | ImageFormat::Jpeg | ImageFormat::WebP) => {}
        _ => return Err(ImageDecodeError::UnsupportedFormat),
    }

    // Inspect dimensions before asking the decoder to allocate pixel buffers.
    let (width, height) = reader
        .into_dimensions()
        .map_err(|error| ImageDecodeError::Decode(error.to_string()))?;

    let pixel_count = validate_dimensions(width, height)?;

    let expected_bytes = pixel_count
        .checked_mul(4)
        .and_then(|length| usize::try_from(length).ok())
        .ok_or(ImageDecodeError::ImageDimensionsTooLarge { width, height })?;

    let mut limits = Limits::default();
    limits.max_image_width = Some(MAX_IMAGE_DIMENSION);
    limits.max_image_height = Some(MAX_IMAGE_DIMENSION);
    limits.max_alloc = Some(MAX_DECODER_ALLOCATION_BYTES);

    let mut reader = ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .map_err(|error| ImageDecodeError::Decode(error.to_string()))?;

    reader.limits(limits);

    let decoded = reader
        .decode()
        .map_err(|error| ImageDecodeError::Decode(error.to_string()))?;

    if decoded.dimensions() != (width, height) {
        return Err(ImageDecodeError::InvalidDimensions);
    }

    let rgba = decoded.into_rgba8().into_raw();

    if rgba.len() != expected_bytes {
        return Err(ImageDecodeError::DecodedBufferLengthMismatch {
            expected: expected_bytes,
            actual: rgba.len(),
        });
    }

    Ok(ImageBitmap {
        width,
        height,
        rgba: rgba.into_boxed_slice(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{ExtendedColorType, ImageEncoder};

    fn make_png() -> Vec<u8> {
        let mut bytes = Vec::new();

        image::codecs::png::PngEncoder::new(&mut bytes)
            .write_image(&[12, 34, 56, 128], 1, 1, ExtendedColorType::Rgba8)
            .unwrap();

        bytes
    }

    fn make_jpeg() -> Vec<u8> {
        let mut bytes = Vec::new();

        image::codecs::jpeg::JpegEncoder::new_with_quality(&mut bytes, 90)
            .write_image(&[40, 80, 120], 1, 1, ExtendedColorType::Rgb8)
            .unwrap();

        bytes
    }

    #[test]
    fn decodes_png_and_preserves_alpha() {
        let bitmap = decode_image(&make_png()).unwrap();

        assert_eq!((bitmap.width(), bitmap.height()), (1, 1));
        assert_eq!(bitmap.pixel_at(0, 0), Some([12, 34, 56, 128]));
        assert_eq!(bitmap.rgba_bytes().len(), 4);
        assert_eq!(bitmap.pixel_at(1, 0), None);
    }

    #[test]
    fn decodes_jpeg_into_rgba_pixels() {
        let bitmap = decode_image(&make_jpeg()).unwrap();

        assert_eq!((bitmap.width(), bitmap.height()), (1, 1));
        assert_eq!(bitmap.rgba_bytes().len(), 4);
        assert_eq!(bitmap.pixel_at(0, 0).unwrap()[3], 255);
    }

    fn make_webp() -> Vec<u8> {
        let mut bytes = Vec::new();

        image::codecs::webp::WebPEncoder::new_lossless(&mut bytes)
            .write_image(&[12, 34, 56, 128], 1, 1, ExtendedColorType::Rgba8)
            .unwrap();

        bytes
    }

    #[test]
    fn decodes_lossless_webp_and_preserves_alpha() {
        let encoded = make_webp();
        let bitmap = decode_image(&encoded).unwrap();

        assert_eq!((bitmap.width(), bitmap.height()), (1, 1));
        assert_eq!(bitmap.pixel_at(0, 0), Some([12, 34, 56, 128]));
        assert_eq!(bitmap.rgba_bytes().len(), 4);
    }

    fn svg_visible_bounds(
        bitmap: &ImageBitmap,
        x_range: std::ops::Range<u32>,
        y_range: std::ops::Range<u32>,
    ) -> Option<(u32, u32, u32, u32)> {
        let width = bitmap.width() as usize;
        let mut bounds: Option<(u32, u32, u32, u32)> = None;

        for (index, pixel) in bitmap.rgba_bytes().chunks_exact(4).enumerate() {
            if pixel[3] == 0 {
                continue;
            }

            let x = (index % width) as u32;
            let y = (index / width) as u32;

            if !x_range.contains(&x) || !y_range.contains(&y) {
                continue;
            }

            bounds = Some(match bounds {
                Some((min_x, min_y, max_x, max_y)) => {
                    (min_x.min(x), min_y.min(y), max_x.max(x), max_y.max(y))
                }
                None => (x, y, x, y),
            });
        }

        bounds
    }

    #[test]
    fn svg_text_anchor_start_middle_and_end_align_differently() {
        let render = |anchor: &str| {
            let svg = format!(
                r##"
                <svg xmlns="http://www.w3.org/2000/svg"
                     width="240" height="64" viewBox="0 0 240 64">
                    <text x="120" y="46"
                          text-anchor="{anchor}"
                          font-family="DejaVu Sans"
                          font-size="30"
                          fill="#000000">Katz</text>
                </svg>
                "##
            );

            decode_image(svg.as_bytes()).unwrap()
        };

        let start = render("start");
        let middle = render("middle");
        let end = render("end");

        let start_bounds =
            svg_visible_bounds(&start, 0..240, 0..64).expect("start-anchored text should render");
        let middle_bounds =
            svg_visible_bounds(&middle, 0..240, 0..64).expect("middle-anchored text should render");
        let end_bounds =
            svg_visible_bounds(&end, 0..240, 0..64).expect("end-anchored text should render");

        assert!(
            start_bounds.0 > middle_bounds.0,
            "middle anchoring should move the left edge left of start anchoring: {start_bounds:?} vs {middle_bounds:?}"
        );
        assert!(
            middle_bounds.0 > end_bounds.0,
            "end anchoring should move the left edge left of middle anchoring: {middle_bounds:?} vs {end_bounds:?}"
        );
        assert!(
            start_bounds.2 > middle_bounds.2,
            "middle anchoring should move the right edge left of start anchoring"
        );
        assert!(
            middle_bounds.2 > end_bounds.2,
            "end anchoring should move the right edge left of middle anchoring"
        );
    }

    #[test]
    fn svg_letter_spacing_increases_text_advance() {
        let render = |spacing: &str| {
            let svg = format!(
                r##"
                <svg xmlns="http://www.w3.org/2000/svg"
                     width="240" height="64" viewBox="0 0 240 64">
                    <text x="8" y="46"
                          font-family="DejaVu Sans"
                          font-size="30"
                          letter-spacing="{spacing}"
                          fill="#000000">Katz</text>
                </svg>
                "##
            );

            decode_image(svg.as_bytes()).unwrap()
        };

        let normal = render("0");
        let spaced = render("8");

        let normal_bounds =
            svg_visible_bounds(&normal, 0..240, 0..64).expect("normally spaced text should render");
        let spaced_bounds =
            svg_visible_bounds(&spaced, 0..240, 0..64).expect("letter-spaced text should render");

        assert_eq!(normal_bounds.0, spaced_bounds.0);
        assert!(
            spaced_bounds.2 >= normal_bounds.2 + 18,
            "8px letter spacing should noticeably increase the right edge: {normal_bounds:?} vs {spaced_bounds:?}"
        );
    }

    #[test]
    fn svg_tspans_support_multiline_absolute_and_relative_positions() {
        let svg = br##"
            <svg xmlns="http://www.w3.org/2000/svg"
                 width="240" height="100" viewBox="0 0 240 100">
                <text font-family="DejaVu Sans"
                      font-size="22" fill="#000000">
                    <tspan x="12" y="28">Top</tspan>
                    <tspan x="12" dy="34">Middle</tspan>
                    <tspan dx="70" dy="0">Right</tspan>
                </text>
            </svg>
        "##;

        let bitmap = decode_image(svg).unwrap();

        let first_line = svg_visible_bounds(&bitmap, 0..240, 0..34)
            .expect("first positioned tspan should render");
        let second_line = svg_visible_bounds(&bitmap, 0..130, 34..70)
            .expect("second positioned tspan should render");
        let shifted_span =
            svg_visible_bounds(&bitmap, 130..240, 34..70).expect("dx-shifted tspan should render");

        assert!(
            second_line.1 > first_line.1,
            "dy should place the second line below the first: {first_line:?} vs {second_line:?}"
        );
        assert!(
            shifted_span.0 > second_line.2,
            "dx should shift the following tspan after the preceding text: {second_line:?} vs {shifted_span:?}"
        );
    }

    #[test]
    fn svg_text_decorations_render_all_three_lines() {
        let render = |decoration: Option<&str>| {
            let decoration_attribute = decoration
                .map(|value| format!("text-decoration=\"{value}\""))
                .unwrap_or_default();
            let svg = format!(
                r##"
                <svg xmlns="http://www.w3.org/2000/svg"
                     width="300" height="80" viewBox="0 0 300 80">
                    <text x="12" y="54"
                          font-family="DejaVu Sans"
                          font-size="34"
                          fill="#000000"
                          {decoration_attribute}>KATZ KATZ</text>
                </svg>
                "##
            );
            decode_image(svg.as_bytes()).unwrap()
        };

        let plain = render(None);
        for decoration in ["underline", "overline", "line-through"] {
            let decorated = render(Some(decoration));
            let changed_pixels = plain
                .rgba_bytes()
                .chunks_exact(4)
                .zip(decorated.rgba_bytes().chunks_exact(4))
                .filter(|(plain_pixel, decorated_pixel)| plain_pixel != decorated_pixel)
                .count();

            assert!(
                changed_pixels > 5,
                "{decoration} should add visible decoration pixels; only {changed_pixels} pixels changed"
            );
        }
    }

    #[test]
    fn svg_baseline_shifts_move_text_above_and_below_alphabetic_baseline() {
        let render = |shift: &str| {
            let svg = format!(
                r##"
                <svg xmlns="http://www.w3.org/2000/svg"
                     width="220" height="100" viewBox="0 0 220 100">
                    <text x="12" y="68"
                          font-family="DejaVu Sans"
                          font-size="36"
                          fill="#000000"><tspan baseline-shift="{shift}">Katz</tspan></text>
                </svg>
                "##
            );
            decode_image(svg.as_bytes()).unwrap()
        };

        let normal = render("baseline");
        let superscript = render("super");
        let subscript = render("sub");

        let normal_bounds =
            svg_visible_bounds(&normal, 0..220, 0..100).expect("baseline text should render");
        let superscript_bounds = svg_visible_bounds(&superscript, 0..220, 0..100)
            .expect("superscript text should render");
        let subscript_bounds =
            svg_visible_bounds(&subscript, 0..220, 0..100).expect("subscript text should render");

        let vertical_midpoint_twice = |bounds: (u32, u32, u32, u32)| bounds.1 + bounds.3;
        assert!(
            vertical_midpoint_twice(superscript_bounds) < vertical_midpoint_twice(normal_bounds),
            "superscript should move glyphs above the alphabetic baseline: {normal_bounds:?} vs {superscript_bounds:?}"
        );
        assert!(
            vertical_midpoint_twice(subscript_bounds) > vertical_midpoint_twice(normal_bounds),
            "subscript should move glyphs below the alphabetic baseline: {normal_bounds:?} vs {subscript_bounds:?}"
        );
    }

    #[test]
    fn svg_text_path_positions_text_along_referenced_curve() {
        let straight_svg = br##"
            <svg xmlns="http://www.w3.org/2000/svg"
                 width="320" height="160" viewBox="0 0 320 160">
                <text x="12" y="130" font-family="DejaVu Sans"
                      font-size="24" fill="#000000">Katz Path</text>
            </svg>
        "##;
        let curved_svg = br##"
            <svg xmlns="http://www.w3.org/2000/svg"
                 width="320" height="160" viewBox="0 0 320 160">
                <defs>
                    <path id="curve" d="M 8 130 C 80 2, 240 2, 312 130"/>
                </defs>
                <text font-family="DejaVu Sans" font-size="24" fill="#000000">
                    <textPath href="#curve" startOffset="0%">Katz Path</textPath>
                </text>
            </svg>
        "##;

        let straight = decode_image(straight_svg).unwrap();
        let curved = decode_image(curved_svg).unwrap();
        let straight_bounds =
            svg_visible_bounds(&straight, 0..320, 0..160).expect("straight text should render");
        let curved_bounds =
            svg_visible_bounds(&curved, 0..320, 0..160).expect("textPath glyphs should render");
        let straight_height = straight_bounds.3 - straight_bounds.1;
        let curved_height = curved_bounds.3 - curved_bounds.1;

        assert!(
            curved_height > straight_height + 12,
            "textPath should follow the curved path and occupy a taller vertical region: {straight_bounds:?} vs {curved_bounds:?}"
        );
    }

    #[test]
    fn svg_text_length_supports_spacing_and_spacing_and_glyph_scaling() {
        let render = |text: &str, text_length: Option<u32>, adjust: &str| {
            let length_attribute = text_length
                .map(|length| format!("textLength=\"{length}\""))
                .unwrap_or_default();
            let svg = format!(
                r##"
                <svg xmlns="http://www.w3.org/2000/svg"
                     width="280" height="100" viewBox="0 0 280 100">
                    <text x="12" y="68"
                          font-family="DejaVu Sans"
                          font-size="36"
                          fill="#000000"
                          lengthAdjust="{adjust}"
                          {length_attribute}>{text}</text>
                </svg>
                "##
            );
            decode_image(svg.as_bytes()).unwrap()
        };

        let natural = render("Katz", None, "spacing");
        let spacing = render("Katz", Some(190), "spacing");
        let spacing_and_glyphs = render("Katz", Some(190), "spacingAndGlyphs");

        let natural_bounds =
            svg_visible_bounds(&natural, 0..280, 0..100).expect("natural text should render");
        let spacing_bounds = svg_visible_bounds(&spacing, 0..280, 0..100)
            .expect("spacing-adjusted text should render");
        let glyph_bounds = svg_visible_bounds(&spacing_and_glyphs, 0..280, 0..100)
            .expect("spacing-and-glyphs text should render");

        let width = |bounds: (u32, u32, u32, u32)| bounds.2 - bounds.0;

        assert!(
            width(spacing_bounds) > width(natural_bounds) + 45,
            "textLength with spacing should increase text advance: {natural_bounds:?} vs {spacing_bounds:?}"
        );
        assert!(
            width(glyph_bounds) > width(natural_bounds) + 45,
            "textLength with spacingAndGlyphs should increase rendered width: {natural_bounds:?} vs {glyph_bounds:?}"
        );

        let normal_glyph = render("M", None, "spacing");
        let scaled_glyph = render("M", Some(150), "spacingAndGlyphs");
        let normal_glyph_bounds = svg_visible_bounds(&normal_glyph, 0..280, 0..100)
            .expect("unadjusted single glyph should render");
        let scaled_glyph_bounds = svg_visible_bounds(&scaled_glyph, 0..280, 0..100)
            .expect("scaled single glyph should render");

        assert!(
            width(scaled_glyph_bounds) > width(normal_glyph_bounds) * 2,
            "spacingAndGlyphs should scale a single glyph, while spacing alone cannot: {normal_glyph_bounds:?} vs {scaled_glyph_bounds:?}"
        );
    }

    #[test]
    fn svg_tspan_coordinate_lists_and_nested_positions_are_applied() {
        let svg = br##"
            <svg xmlns="http://www.w3.org/2000/svg"
                 width="320" height="145" viewBox="0 0 320 145">
                <text font-family="DejaVu Sans" font-size="26" fill="#000000">
                    <tspan x="12 112 212" y="40">ABC</tspan>
                    <tspan x="12 70 128" y="100">DEF<tspan x="230">G</tspan>H</tspan>
                </text>
            </svg>
        "##;

        let bitmap = decode_image(svg).unwrap();

        let first = svg_visible_bounds(&bitmap, 0..75, 0..55)
            .expect("first character coordinate should render");
        let second = svg_visible_bounds(&bitmap, 85..175, 0..55)
            .expect("second character coordinate should render");
        let third = svg_visible_bounds(&bitmap, 185..280, 0..55)
            .expect("third character coordinate should render");

        assert!(
            second.0 > first.0 + 50 && third.0 > second.0 + 50,
            "the x coordinate list should position successive characters independently: {first:?}, {second:?}, {third:?}"
        );

        let nested_first = svg_visible_bounds(&bitmap, 0..65, 55..145)
            .expect("first nested tspan character should render");
        let nested_second = svg_visible_bounds(&bitmap, 60..120, 55..145)
            .expect("second nested tspan character should render");
        let nested_third = svg_visible_bounds(&bitmap, 120..190, 55..145)
            .expect("third nested tspan character should render");
        let nested_override = svg_visible_bounds(&bitmap, 210..320, 55..145)
            .expect("nested tspan x override should render");

        assert!(
            nested_first.0 < nested_second.0 && nested_second.0 < nested_third.0,
            "the parent tspan coordinate list should position D, E, and F: {nested_first:?}, {nested_second:?}, {nested_third:?}"
        );
        assert!(
            nested_override.0 >= 210,
            "the nested tspan x coordinate should override the next character position: {nested_override:?}"
        );
    }

    #[test]
    fn svg_tspan_rotate_list_rotates_each_character() {
        let render = |rotate: Option<&str>| {
            let rotate_attribute = rotate
                .map(|value| format!("rotate=\"{value}\""))
                .unwrap_or_default();
            let svg = format!(
                r##"
                <svg xmlns="http://www.w3.org/2000/svg"
                     width="320" height="180" viewBox="0 0 320 180">
                    <text x="80" y="112"
                          font-family="DejaVu Sans"
                          font-size="42"
                          fill="#000000"
                          {rotate_attribute}>MMMM</text>
                </svg>
                "##
            );
            decode_image(svg.as_bytes()).unwrap()
        };

        let normal = render(None);
        let rotated = render(Some("45"));

        let normal_bounds =
            svg_visible_bounds(&normal, 0..320, 0..180).expect("normal text should render");
        let rotated_bounds =
            svg_visible_bounds(&rotated, 0..320, 0..180).expect("rotated text should render");

        let normal_height = normal_bounds.3 - normal_bounds.1;
        let rotated_height = rotated_bounds.3 - rotated_bounds.1;

        assert_ne!(
            normal.rgba_bytes(),
            rotated.rgba_bytes(),
            "a 45-degree rotation list should change the rendered glyph pixels"
        );
        assert!(
            rotated_height > normal_height + 8,
            "rotating each glyph should increase the visible vertical extent: {normal_bounds:?} vs {rotated_bounds:?}"
        );
    }

    #[test]
    fn svg_vertical_writing_mode_positions_text_in_a_vertical_column() {
        let render = |writing_mode: Option<&str>| {
            let mode_attribute = writing_mode
                .map(|value| format!("writing-mode=\"{value}\""))
                .unwrap_or_default();

            let svg = format!(
                r##"
                <svg xmlns="http://www.w3.org/2000/svg"
                     width="260" height="180" viewBox="0 0 260 180">
                    <text x="120" y="24"
                          font-family="DejaVu Sans"
                          font-size="30"
                          fill="#000000"
                          {mode_attribute}>KATZ</text>
                </svg>
                "##
            );

            decode_image(svg.as_bytes()).unwrap()
        };

        let horizontal = render(None);
        let vertical = render(Some("tb"));

        let horizontal_bounds =
            svg_visible_bounds(&horizontal, 0..260, 0..180).expect("horizontal text should render");
        let vertical_bounds =
            svg_visible_bounds(&vertical, 0..260, 0..180).expect("vertical text should render");

        let width = |bounds: (u32, u32, u32, u32)| bounds.2 - bounds.0;
        let height = |bounds: (u32, u32, u32, u32)| bounds.3 - bounds.1;

        assert!(
            width(horizontal_bounds) > height(horizontal_bounds) * 2,
            "left-to-right text should occupy a horizontal region: {horizontal_bounds:?}"
        );
        assert!(
            height(vertical_bounds) > width(vertical_bounds) * 2,
            "top-to-bottom writing should occupy a vertical column: {vertical_bounds:?}"
        );
    }

    #[test]
    fn svg_dominant_and_alignment_baselines_change_horizontal_text_position() {
        let render = |baseline_attribute: &str, value: &str| {
            let svg = format!(
                r##"
                <svg xmlns="http://www.w3.org/2000/svg"
                     width="240" height="110" viewBox="0 0 240 110">
                    <text x="12" y="68"
                          font-family="DejaVu Sans"
                          font-size="34"
                          fill="#000000"
                          {baseline_attribute}="{value}">Katz</text>
                </svg>
                "##
            );

            decode_image(svg.as_bytes()).unwrap()
        };

        let alphabetic_dominant = render("dominant-baseline", "alphabetic");
        let hanging_dominant = render("dominant-baseline", "hanging");
        let alphabetic_alignment = render("alignment-baseline", "alphabetic");
        let central_alignment = render("alignment-baseline", "central");

        let bounds = |bitmap: &ImageBitmap| {
            svg_visible_bounds(bitmap, 0..240, 0..110)
                .expect("baseline-positioned text should render")
        };

        let alphabetic_dominant_bounds = bounds(&alphabetic_dominant);
        let hanging_dominant_bounds = bounds(&hanging_dominant);
        let alphabetic_alignment_bounds = bounds(&alphabetic_alignment);
        let central_alignment_bounds = bounds(&central_alignment);

        assert_ne!(
            alphabetic_dominant.rgba_bytes(),
            hanging_dominant.rgba_bytes(),
            "hanging dominant-baseline should change glyph placement"
        );
        assert_ne!(
            alphabetic_alignment.rgba_bytes(),
            central_alignment.rgba_bytes(),
            "central alignment-baseline should change glyph placement"
        );

        assert_ne!(
            alphabetic_dominant_bounds.1, hanging_dominant_bounds.1,
            "hanging dominant-baseline should shift the rendered top edge: {alphabetic_dominant_bounds:?} vs {hanging_dominant_bounds:?}"
        );
        assert_ne!(
            alphabetic_alignment_bounds.1, central_alignment_bounds.1,
            "central alignment-baseline should shift the rendered top edge: {alphabetic_alignment_bounds:?} vs {central_alignment_bounds:?}"
        );
    }

    #[test]
    fn svg_vertical_baselines_shift_along_the_inline_axis() {
        let render = |attribute: &str, value: &str| {
            let svg = format!(
                r##"
                <svg xmlns="http://www.w3.org/2000/svg"
                     width="260" height="180" viewBox="0 0 260 180">
                    <text x="125" y="28"
                          writing-mode="tb"
                          font-family="DejaVu Sans"
                          font-size="34"
                          fill="#000000"
                          {attribute}="{value}">Katz</text>
                </svg>
                "##
            );
            decode_image(svg.as_bytes()).unwrap()
        };

        let bounds = |bitmap: &ImageBitmap| {
            svg_visible_bounds(bitmap, 0..260, 0..180)
                .expect("vertical baseline text should render")
        };

        let dominant_alphabetic = render("dominant-baseline", "alphabetic");
        let dominant_hanging = render("dominant-baseline", "hanging");
        let alignment_alphabetic = render("alignment-baseline", "alphabetic");
        let alignment_central = render("alignment-baseline", "central");

        assert_ne!(
            bounds(&dominant_alphabetic).0,
            bounds(&dominant_hanging).0,
            "vertical dominant-baseline should change inline-axis position"
        );
        assert_ne!(
            bounds(&alignment_alphabetic).0,
            bounds(&alignment_central).0,
            "vertical alignment-baseline should change inline-axis position"
        );
    }

    #[test]
    fn svg_text_orientation_and_legacy_glyph_orientation_are_applied() {
        let render_vertical = |attribute: &str| {
            let svg = format!(
                r##"
                <svg xmlns="http://www.w3.org/2000/svg"
                     width="260" height="180" viewBox="0 0 260 180">
                    <text x="130" y="20"
                          writing-mode="tb"
                          font-family="DejaVu Sans"
                          font-size="32"
                          fill="#000000"
                          {attribute}>AB</text>
                </svg>
                "##
            );
            decode_image(svg.as_bytes()).unwrap()
        };

        let mixed = render_vertical("text-orientation=\"mixed\"");
        let upright = render_vertical("text-orientation=\"upright\"");
        let sideways = render_vertical("text-orientation=\"sideways\"");
        let legacy_auto = render_vertical("glyph-orientation-vertical=\"auto\"");
        let legacy_zero = render_vertical("glyph-orientation-vertical=\"0\"");
        let legacy_ninety = render_vertical("glyph-orientation-vertical=\"90\"");

        assert_ne!(
            mixed.rgba_bytes(),
            upright.rgba_bytes(),
            "upright should differ from mixed for Latin glyphs"
        );
        assert_eq!(mixed.rgba_bytes(), legacy_auto.rgba_bytes());
        assert_eq!(upright.rgba_bytes(), legacy_zero.rgba_bytes());
        assert_eq!(sideways.rgba_bytes(), legacy_ninety.rgba_bytes());

        let nested_svg = br##"
            <svg xmlns="http://www.w3.org/2000/svg"
                 width="260" height="180" viewBox="0 0 260 180">
                <text x="130" y="20" writing-mode="tb"
                      text-orientation="upright"
                      font-family="DejaVu Sans" font-size="32" fill="#000000">
                    <tspan>A</tspan><tspan text-orientation="sideways">B</tspan>
                </text>
            </svg>
        "##;
        let nested = decode_image(nested_svg).unwrap();
        assert_ne!(
            nested.rgba_bytes(),
            upright.rgba_bytes(),
            "a nested tspan should override inherited text-orientation"
        );

        let render_horizontal = |attribute: &str| {
            let svg = format!(
                r##"
                <svg xmlns="http://www.w3.org/2000/svg"
                     width="220" height="100" viewBox="0 0 220 100">
                    <text x="15" y="68"
                          font-family="DejaVu Sans"
                          font-size="40"
                          fill="#000000"
                          {attribute}>AB</text>
                </svg>
                "##
            );
            decode_image(svg.as_bytes()).unwrap()
        };

        let horizontal_zero = render_horizontal("glyph-orientation-horizontal=\"0\"");
        let horizontal_ninety = render_horizontal("glyph-orientation-horizontal=\"90\"");
        assert_ne!(
            horizontal_zero.rgba_bytes(),
            horizontal_ninety.rgba_bytes(),
            "legacy horizontal glyph orientation should rotate glyphs"
        );
    }

    #[test]
    fn svg_text_selects_bold_italic_and_bold_italic_font_faces() {
        let render = |weight: &str, style: &str| {
            let svg = format!(
                r##"
                <svg xmlns="http://www.w3.org/2000/svg"
                     width="200" height="64" viewBox="0 0 200 64">
                    <text x="8" y="48"
                          font-family="DejaVu Sans"
                          font-size="40"
                          font-weight="{weight}"
                          font-style="{style}"
                          fill="#000000">Katz</text>
                </svg>
                "##
            );
            decode_image(svg.as_bytes()).unwrap()
        };

        let regular = render("normal", "normal");
        let bold = render("bold", "normal");
        let italic = render("normal", "italic");
        let bold_italic = render("bold", "italic");

        for (name, bitmap) in [
            ("regular", &regular),
            ("bold", &bold),
            ("italic", &italic),
            ("bold italic", &bold_italic),
        ] {
            let visible_pixels = bitmap
                .rgba_bytes()
                .chunks_exact(4)
                .filter(|pixel| pixel[3] > 0)
                .count();

            assert!(
                visible_pixels > 100,
                "{name} SVG text should render visible glyphs; got {visible_pixels} pixels"
            );
        }

        assert_ne!(
            regular.rgba_bytes(),
            bold.rgba_bytes(),
            "bold should select a distinct bold face"
        );
        assert_ne!(
            regular.rgba_bytes(),
            italic.rgba_bytes(),
            "italic should select a distinct oblique face"
        );
        assert_ne!(
            bold.rgba_bytes(),
            bold_italic.rgba_bytes(),
            "bold italic should select the combined face"
        );
        assert_ne!(
            italic.rgba_bytes(),
            bold_italic.rgba_bytes(),
            "bold italic should differ from regular italic"
        );
    }

    #[test]
    fn renders_svg_text_with_bundled_dejavu_font() {
        let svg = br##"
            <svg xmlns="http://www.w3.org/2000/svg"
                 width="120" height="32" viewBox="0 0 120 32">
                <text x="2" y="25"
                      font-family="DejaVu Sans"
                      font-size="22"
                      fill="#ffffff">Katz</text>
            </svg>
        "##;

        let bitmap = decode_image(svg).unwrap();
        let visible_pixels = bitmap
            .rgba_bytes()
            .chunks_exact(4)
            .filter(|pixel| pixel[3] != 0)
            .count();

        assert_eq!((bitmap.width(), bitmap.height()), (120, 32));
        assert!(
            visible_pixels > 50,
            "SVG text should produce visible glyph pixels, got {visible_pixels}"
        );
        assert!(
            bitmap
                .rgba_bytes()
                .chunks_exact(4)
                .any(|pixel| pixel == [255, 255, 255, 255]),
            "opaque white glyph pixels should be present"
        );
    }

    #[test]
    fn svg_text_uses_bundled_font_for_default_and_generic_families() {
        let svg = br#"
            <svg xmlns="http://www.w3.org/2000/svg"
                 width="260" height="48" viewBox="0 0 260 48">
                <text x="2" y="18" font-size="14">Default</text>
                <text x="2" y="42" font-size="14"
                      font-family="sans-serif">Sans</text>
                <text x="85" y="42" font-size="14"
                      font-family="serif">Serif</text>
                <text x="170" y="42" font-size="14"
                      font-family="monospace">Mono</text>
            </svg>
        "#;

        let bitmap = decode_image(svg).unwrap();
        let visible_pixels = bitmap
            .rgba_bytes()
            .chunks_exact(4)
            .filter(|pixel| pixel[3] != 0)
            .count();

        assert!(
            visible_pixels > 100,
            "default and generic SVG font families should render glyphs, got {visible_pixels}"
        );
    }

    #[test]
    fn decodes_svg_shapes_and_preserves_transparency() {
        let svg = br##"
            <svg xmlns="http://www.w3.org/2000/svg"
                 width="2" height="1" viewBox="0 0 2 1">
                <rect x="0" y="0" width="1" height="1" fill="#ff0000"/>
                <rect x="1" y="0" width="1" height="1"
                      fill="#0000ff" fill-opacity="0.5"/>
            </svg>
        "##;

        let bitmap = decode_image(svg).unwrap();

        assert_eq!((bitmap.width(), bitmap.height()), (2, 1));
        assert_eq!(bitmap.pixel_at(0, 0), Some([255, 0, 0, 255]));
        assert_eq!(bitmap.pixel_at(1, 0), Some([0, 0, 255, 128]));
    }

    #[test]
    fn svg_dimensions_are_checked_before_raster_allocation() {
        let svg = br#"
            <svg xmlns="http://www.w3.org/2000/svg"
                 width="8193" height="1">
                <rect width="8193" height="1" fill="red"/>
            </svg>
        "#;

        assert!(matches!(
            decode_image(svg),
            Err(ImageDecodeError::ImageDimensionsTooLarge {
                width: 8193,
                height: 1
            })
        ));
    }

    #[test]
    fn malformed_svg_is_rejected() {
        let svg = br#"<svg xmlns="http://www.w3.org/2000/svg"><rect>"#;

        assert!(matches!(
            decode_image(svg),
            Err(ImageDecodeError::Decode(_))
        ));
    }

    #[test]
    fn svg_nested_external_and_data_images_are_not_loaded() {
        let svg = br#"
            <svg xmlns="http://www.w3.org/2000/svg"
                 width="3" height="1" viewBox="0 0 3 1">
                <image href="file:///etc/passwd" x="0" y="0" width="1" height="1"/>
                <image href="https://example.invalid/image.png"
                       x="1" y="0" width="1" height="1"/>
                <image href="data:image/png;base64,AAAA"
                       x="2" y="0" width="1" height="1"/>
            </svg>
        "#;

        let bitmap = decode_image(svg).unwrap();

        assert_eq!((bitmap.width(), bitmap.height()), (3, 1));
        assert_eq!(bitmap.rgba_bytes(), &[0; 12]);
    }

    #[test]
    fn rejects_empty_and_unrecognized_data() {
        assert_eq!(decode_image(&[]), Err(ImageDecodeError::EmptyInput));
        assert_eq!(
            decode_image(b"not an image"),
            Err(ImageDecodeError::UnsupportedFormat)
        );
    }

    #[test]
    fn rejects_encoded_data_over_the_limit() {
        let bytes = vec![0; MAX_ENCODED_IMAGE_BYTES + 1];

        assert_eq!(
            decode_image(&bytes),
            Err(ImageDecodeError::EncodedDataTooLarge {
                limit: MAX_ENCODED_IMAGE_BYTES
            })
        );
    }

    #[test]
    fn dimension_limits_are_checked_before_decoding() {
        assert_eq!(
            validate_dimensions(0, 1),
            Err(ImageDecodeError::InvalidDimensions)
        );

        assert!(matches!(
            validate_dimensions(MAX_IMAGE_DIMENSION + 1, 1),
            Err(ImageDecodeError::ImageDimensionsTooLarge { .. })
        ));

        assert!(matches!(
            validate_dimensions(4097, 4096),
            Err(ImageDecodeError::ImageDimensionsTooLarge { .. })
        ));

        assert_eq!(validate_dimensions(1024, 1024), Ok(1_048_576));
    }
}

#[cfg(test)]
mod rgba8_constructor_tests {
    use super::*;

    #[test]
    fn constructs_a_bounded_rgba8_bitmap() {
        let bitmap = ImageBitmap::from_rgba8(2, 1, vec![255, 0, 0, 255, 0, 128, 255, 64]).unwrap();

        assert_eq!(bitmap.width(), 2);
        assert_eq!(bitmap.height(), 1);
        assert_eq!(bitmap.pixel_at(0, 0), Some([255, 0, 0, 255]));
        assert_eq!(bitmap.pixel_at(1, 0), Some([0, 128, 255, 64]));
    }

    #[test]
    fn rejects_invalid_dimensions_and_buffer_lengths() {
        assert_eq!(
            ImageBitmap::from_rgba8(0, 1, Vec::new()),
            Err(ImageDecodeError::InvalidDimensions)
        );

        assert_eq!(
            ImageBitmap::from_rgba8(1, 1, vec![1, 2, 3]),
            Err(ImageDecodeError::DecodedBufferLengthMismatch {
                expected: 4,
                actual: 3,
            })
        );
    }
}
