use image::ImageReader;

pub const MAX_EDGE: u32 = 256;
const MAX_SOURCE_DIMENSION: u32 = 8_192;
const MAX_DECODE_ALLOC: u64 = 128 * 1024 * 1024;

pub struct Generated {
    pub rgba: Vec<u8>,
    pub width: u32,
    pub height: u32,
    pub source: (u32, u32),
}

/// Decode an image off the UI thread and return raw RGBA thumbnail pixels plus source dimensions.
pub fn generate(body: &[u8]) -> Option<Generated> {
    let mut reader = ImageReader::new(std::io::Cursor::new(body))
        .with_guessed_format()
        .ok()?;
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(MAX_SOURCE_DIMENSION);
    limits.max_image_height = Some(MAX_SOURCE_DIMENSION);
    limits.max_alloc = Some(MAX_DECODE_ALLOC);
    reader.limits(limits);

    let decoded = reader.decode().ok()?;
    let (width, height) = (decoded.width(), decoded.height());
    if width == 0 || height == 0 {
        return None;
    }

    let scaled = if width.max(height) > MAX_EDGE {
        decoded.thumbnail(MAX_EDGE, MAX_EDGE)
    } else {
        decoded
    };
    let rgba = scaled.to_rgba8();
    let (thumb_width, thumb_height) = rgba.dimensions();

    Some(Generated {
        rgba: rgba.into_raw(),
        width: thumb_width,
        height: thumb_height,
        source: (width, height),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn encode_png(width: u32, height: u32) -> Vec<u8> {
        let mut buffer = Vec::new();
        let image = image::RgbaImage::from_pixel(width, height, image::Rgba([10, 20, 30, 255]));
        image::DynamicImage::ImageRgba8(image)
            .write_to(
                &mut std::io::Cursor::new(&mut buffer),
                image::ImageFormat::Png,
            )
            .unwrap();
        buffer
    }

    #[test]
    fn small_images_keep_their_dimensions_and_produce_rgba_pixels() {
        let source = encode_png(4, 2);
        let thumbnail = generate(&source).unwrap();

        assert_eq!(thumbnail.source, (4, 2));
        assert_eq!((thumbnail.width, thumbnail.height), (4, 2));
        assert_eq!(thumbnail.rgba.len(), 4 * 2 * 4);
    }

    #[test]
    fn large_images_are_bounded_to_the_thumbnail_edge() {
        let source = encode_png(1000, 500);
        let thumbnail = generate(&source).unwrap();

        assert_eq!(thumbnail.source, (1000, 500));
        assert!(thumbnail.width.max(thumbnail.height) <= MAX_EDGE);
        assert_eq!(
            thumbnail.rgba.len(),
            (thumbnail.width * thumbnail.height * 4) as usize
        );
    }

    #[test]
    fn nonsense_and_empty_input_are_refused() {
        assert!(generate(b"not an image").is_none());
        assert!(generate(&[]).is_none());
    }

    #[test]
    fn oversized_dimensions_are_refused_by_the_limits() {
        let source = encode_png(MAX_SOURCE_DIMENSION + 1, 1);
        assert!(generate(&source).is_none());
    }
}
