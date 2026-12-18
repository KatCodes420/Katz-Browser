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
                write!(f, "only PNG, JPEG, and WebP images are supported")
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

/// Decode PNG, JPEG, or WebP bytes into a bounded RGBA8 bitmap.
///
/// Format is detected from the encoded bytes rather than the filename or
/// response Content-Type. Dimensions are checked before full decoding.
pub fn decode_image(bytes: &[u8]) -> Result<ImageBitmap, ImageDecodeError> {
    if bytes.is_empty() {
        return Err(ImageDecodeError::EmptyInput);
    }

    if bytes.len() > MAX_ENCODED_IMAGE_BYTES {
        return Err(ImageDecodeError::EncodedDataTooLarge {
            limit: MAX_ENCODED_IMAGE_BYTES,
        });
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
