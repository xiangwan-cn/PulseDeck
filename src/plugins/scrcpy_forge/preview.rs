//! Bounded, thumbnail-sized decoding shared by periodic and realtime previews.
use gtk::prelude::*;
use std::{
    io::Cursor,
    sync::{Arc, LazyLock},
};
use tokio_util::sync::CancellationToken;

pub const MAX_VISIBLE_PREVIEWS: usize = 16;
const MAX_COMPRESSED: usize = 8 * 1024 * 1024;
const MAX_INPUT_DIMENSION: u32 = 8192;
const MAX_SOURCE_PIXELS: u64 = 16 * 1024 * 1024;
const MAX_TEXTURE_DIMENSION: u32 = 1024;
static PERMITS: LazyLock<Arc<tokio::sync::Semaphore>> =
    LazyLock::new(|| Arc::new(tokio::sync::Semaphore::new(2)));

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Size {
    pub width: u32,
    pub height: u32,
}
impl Size {
    pub fn for_card(width: i32, height: i32) -> Self {
        Self {
            width: (width.max(1) as u32)
                .saturating_mul(2)
                .min(MAX_TEXTURE_DIMENSION),
            height: (height.max(1) as u32)
                .saturating_mul(2)
                .min(MAX_TEXTURE_DIMENSION),
        }
    }
}

fn read_pixels(bytes: &[u8], size: Size) -> anyhow::Result<image::RgbaImage> {
    anyhow::ensure!(
        !bytes.is_empty() && bytes.len() <= MAX_COMPRESSED,
        "预览图片超过大小限制"
    );
    let reader = image::ImageReader::new(Cursor::new(bytes)).with_guessed_format()?;
    let format = reader
        .format()
        .ok_or_else(|| anyhow::anyhow!("无法识别预览图片格式"))?;
    anyhow::ensure!(
        matches!(format, image::ImageFormat::Jpeg | image::ImageFormat::Png),
        "仅支持 JPEG/PNG 预览"
    );
    let (width, height) = reader.into_dimensions()?;
    anyhow::ensure!(
        width > 0
            && height > 0
            && width <= MAX_INPUT_DIMENSION
            && height <= MAX_INPUT_DIMENSION
            && u64::from(width) * u64::from(height) <= MAX_SOURCE_PIXELS,
        "预览图片尺寸超过限制"
    );
    let mut reader = image::ImageReader::with_format(Cursor::new(bytes), format);
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(MAX_INPUT_DIMENSION);
    limits.max_image_height = Some(MAX_INPUT_DIMENSION);
    limits.max_alloc = Some(80 * 1024 * 1024);
    reader.limits(limits);
    let image = reader.decode()?;
    if width > size.width || height > size.height {
        Ok(image.thumbnail(size.width, size.height).into_rgba8())
    } else {
        Ok(image.into_rgba8())
    }
}

pub async fn decode(
    bytes: bytes::Bytes,
    size: Size,
    cancellation: CancellationToken,
) -> anyhow::Result<gtk::gdk::Texture> {
    let permit = tokio::select! {
        _ = cancellation.cancelled() => anyhow::bail!("preview cancelled"),
        permit = PERMITS.clone().acquire_owned() => permit?,
    };
    let worker_token = cancellation.clone();
    let task = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        anyhow::ensure!(!worker_token.is_cancelled(), "preview cancelled");
        let pixels = read_pixels(&bytes, size)?;
        let (width, height) = pixels.dimensions();
        let data = glib::Bytes::from_owned(pixels.into_raw());
        let texture = gtk::gdk::MemoryTexture::new(
            width as i32,
            height as i32,
            gtk::gdk::MemoryFormat::R8g8b8a8,
            &data,
            width as usize * 4,
        )
        .upcast();
        crate::core::power_debug::increment(crate::core::power_debug::Counter::ImageDecode);
        Ok::<_, anyhow::Error>(texture)
    });
    tokio::select! {
        _ = cancellation.cancelled() => anyhow::bail!("preview cancelled"),
        result = task => result?,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn decode_thumbnail_preserves_aspect_and_bounds_memory() {
        let input = image::DynamicImage::new_rgb8(720, 1280);
        let mut buffer = Cursor::new(Vec::new());
        input
            .write_to(&mut buffer, image::ImageFormat::Png)
            .unwrap();
        let image = read_pixels(
            &buffer.into_inner(),
            Size {
                width: 160,
                height: 256,
            },
        )
        .unwrap();
        assert_eq!(image.dimensions(), (144, 256));
        assert!(image.into_raw().len() <= 160 * 256 * 4);
    }
}
