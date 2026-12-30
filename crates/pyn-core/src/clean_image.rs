//! Cleaning an uploaded image: it is decoded in full and encoded again, so nothing of the file but its pixels is stored
//! and served.

use std::io::Cursor;

use image::codecs::jpeg::JpegEncoder;
use image::codecs::png::{CompressionType, FilterType, PngEncoder};
use image::codecs::webp::WebPEncoder;
use image::{
    DynamicImage, ImageDecoder, ImageError, ImageFormat, ImageReader, ImageResult, Limits,
};
use tokio::sync::Semaphore;

use crate::error::{PynError, Result};
use crate::profile::{ImageKind, MAX_AVATAR_BYTES};

/// The longest side of an uploaded image, in pixels.
pub const MAX_IMAGE_SIDE: u32 = 4096;
/// The most bytes the decoded pixels may take: the largest image at four bytes a pixel.
const MAX_DECODED_BYTES: u64 = 64 << 20;
const JPEG_QUALITY: u8 = 90;
/// How many images the process decodes at once; the largest take well over 100 MiB each while they are worked on.
static DECODING: Semaphore = Semaphore::const_new(2);

/// An image as this server encoded it, at most `MAX_AVATAR_BYTES` long.
#[derive(Debug, Clone)]
pub(crate) struct CleanImage {
    pub kind: ImageKind,
    pub bytes: Vec<u8>,
}

impl CleanImage {
    /// Decodes `bytes` as `kind` and encodes the pixels again in the same format, on the blocking pool. `what` names the
    /// image in the messages.
    pub async fn new(kind: ImageKind, bytes: Vec<u8>, what: &'static str) -> Result<Self> {
        let failed = |e: String| PynError::Storage(format!("decoding an image: {e}"));
        let slot = DECODING
            .acquire()
            .await
            .map_err(|e| failed(e.to_string()))?;
        tokio::task::spawn_blocking(move || {
            // Held until the work ends, which a request that goes away does not stop.
            let _slot = slot;
            let bytes = encoded_again(&bytes, kind).map_err(|e| refusal(&e, kind, what))?;
            Ok(Self { kind, bytes })
        })
        .await
        .map_err(|e| failed(e.to_string()))?
    }
}

fn refusal(error: &ImageError, kind: ImageKind, what: &str) -> PynError {
    PynError::UnsupportedImage(match error {
        ImageError::Limits(_) => format!(
            "the {what} is too large: at most {MAX_IMAGE_SIDE} pixels a side and {} MiB decoded",
            MAX_DECODED_BYTES >> 20
        ),
        _ => format!("the {what} is not a valid {} image", kind.media_type()),
    })
}

/// The first frame of the image, turned as its EXIF orientation says and halved until it fits `MAX_AVATAR_BYTES`.
fn encoded_again(bytes: &[u8], kind: ImageKind) -> ImageResult<Vec<u8>> {
    let mut limits = Limits::default();
    limits.max_image_width = Some(MAX_IMAGE_SIDE);
    limits.max_image_height = Some(MAX_IMAGE_SIDE);
    limits.max_alloc = Some(MAX_DECODED_BYTES);
    let format = match kind {
        ImageKind::Png => ImageFormat::Png,
        ImageKind::Jpeg => ImageFormat::Jpeg,
        ImageKind::Webp => ImageFormat::WebP,
    };
    let mut reader = ImageReader::with_format(Cursor::new(bytes), format);
    reader.limits(limits.clone());
    let mut decoder = reader.into_decoder()?;
    limits.reserve(decoder.total_bytes())?;
    let orientation = decoder.orientation()?;
    let mut image = DynamicImage::from_decoder(decoder)?;
    image.apply_orientation(orientation);
    loop {
        let out = encode(&image, kind)?;
        if out.len() as u64 <= MAX_AVATAR_BYTES {
            return Ok(out);
        }
        let (width, height) = (image.width() / 2, image.height() / 2);
        image = image.thumbnail_exact(width.max(1), height.max(1));
    }
}

fn encode(image: &DynamicImage, kind: ImageKind) -> ImageResult<Vec<u8>> {
    let mut out = Vec::new();
    match kind {
        ImageKind::Png => image.write_with_encoder(PngEncoder::new_with_quality(
            &mut out,
            CompressionType::Default,
            FilterType::Adaptive,
        ))?,
        ImageKind::Jpeg => {
            image.write_with_encoder(JpegEncoder::new_with_quality(&mut out, JPEG_QUALITY))?;
        }
        ImageKind::Webp => image.write_with_encoder(WebPEncoder::new_lossless(&mut out))?,
    }
    Ok(out)
}

/// A small image for tests, another one for each `seed`. A PNG or WebP is stored as it is, byte for byte.
#[cfg(any(test, feature = "contract", feature = "test-support"))]
pub fn sample_image(kind: ImageKind, seed: u8) -> Vec<u8> {
    let pixels = image::RgbImage::from_fn(16, 8, |x, _| {
        image::Rgb(if x < 8 {
            [seed, 40, 200]
        } else {
            [220, seed, 10]
        })
    });
    encode(&pixels.into(), kind).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use image::ImageEncoder;

    use super::*;

    const KINDS: [ImageKind; 3] = [ImageKind::Png, ImageKind::Jpeg, ImageKind::Webp];
    const SCRIPT: &[u8] = b"<script>alert(1)</script>";

    async fn clean(kind: ImageKind, bytes: Vec<u8>) -> Result<Vec<u8>> {
        assert_eq!(ImageKind::sniff(&bytes), Some(kind));
        Ok(CleanImage::new(kind, bytes, "avatar").await?.bytes)
    }

    fn decoded(bytes: &[u8]) -> DynamicImage {
        image::load_from_memory(bytes).unwrap()
    }

    fn holds(bytes: &[u8], part: &[u8]) -> bool {
        bytes.windows(part.len()).any(|w| w == part)
    }

    /// EXIF that says the picture is to be turned by 90 degrees, with `SCRIPT` behind its one entry.
    fn exif() -> Vec<u8> {
        let mut b = b"II*\0\x08\0\0\0\x01\0\x12\x01\x03\0\x01\0\0\0\x06\0\0\0\0\0\0\0".to_vec();
        b.extend(SCRIPT);
        b
    }

    fn png_chunk(kind: &[u8; 4], data: &[u8]) -> Vec<u8> {
        let mut body = kind.to_vec();
        body.extend(data);
        let mut crc = u32::MAX;
        for &byte in &body {
            crc ^= u32::from(byte);
            for _ in 0..8 {
                crc = (crc >> 1) ^ (0xEDB8_8320 & (crc & 1).wrapping_neg());
            }
        }
        let mut chunk = u32::try_from(data.len()).unwrap().to_be_bytes().to_vec();
        chunk.extend(body);
        chunk.extend((!crc).to_be_bytes());
        chunk
    }

    /// The data of the chunk `kind` of a PNG.
    fn png_data(png: &[u8], kind: &[u8; 4]) -> Vec<u8> {
        let mut at = 8;
        loop {
            let len = u32::from_be_bytes(png[at..at + 4].try_into().unwrap()) as usize;
            if &png[at + 4..at + 8] == kind {
                return png[at + 8..at + 8 + len].to_vec();
            }
            at += len + 12;
        }
    }

    #[tokio::test]
    async fn a_script_behind_a_valid_header_is_refused() {
        for kind in KINDS {
            let mut bytes = sample_image(kind, 1);
            bytes.truncate(if kind == ImageKind::Jpeg { 4 } else { 33 });
            bytes.extend(SCRIPT.repeat(4));
            let err = clean(kind, bytes).await.unwrap_err();
            assert_eq!(err.code(), "unsupported_image", "{kind:?}");
            assert!(err.to_string().contains(kind.media_type()), "{err}");
        }
    }

    #[tokio::test]
    async fn what_is_appended_to_an_image_is_dropped() {
        for kind in KINDS {
            let image = sample_image(kind, 1);
            let mut bytes = image.clone();
            bytes.extend(SCRIPT);
            let out = clean(kind, bytes).await.unwrap();
            assert!(!holds(&out, SCRIPT), "{kind:?}");
            assert_eq!(ImageKind::sniff(&out), Some(kind));
            if kind != ImageKind::Jpeg {
                assert_eq!(out, image, "{kind:?}");
            }
        }
    }

    #[tokio::test]
    async fn metadata_is_dropped_and_the_orientation_it_gave_is_applied() {
        fn with<E: ImageEncoder>(mut encoder: E, image: &DynamicImage) {
            encoder.set_exif_metadata(exif()).unwrap();
            encoder.set_icc_profile(SCRIPT.to_vec()).unwrap();
            image.write_with_encoder(encoder).unwrap();
        }
        for kind in KINDS {
            let image = decoded(&sample_image(kind, 1));
            let mut bytes = Vec::new();
            match kind {
                ImageKind::Png => with(PngEncoder::new(&mut bytes), &image),
                ImageKind::Jpeg => with(JpegEncoder::new(&mut bytes), &image),
                ImageKind::Webp => with(WebPEncoder::new_lossless(&mut bytes), &image),
            }
            assert!(holds(&bytes, SCRIPT), "{kind:?}");
            let out = clean(kind, bytes).await.unwrap();
            assert!(!holds(&out, SCRIPT) && !holds(&out, b"II*\0"), "{kind:?}");
            let out = decoded(&out).to_rgb8();
            assert_eq!(out.dimensions(), (8, 16), "{kind:?}");
            assert!(
                out.get_pixel(4, 2)[2] > 150,
                "{kind:?}: the left side is on top"
            );
            assert!(out.get_pixel(4, 13)[0] > 150, "{kind:?}");
        }
    }

    #[tokio::test]
    async fn an_animation_keeps_its_first_frame() {
        let [first, second] = [1, 2].map(|seed| sample_image(ImageKind::Png, seed));
        let frame = |sequence: u32| {
            let mut data = sequence.to_be_bytes().to_vec();
            data.extend([16u32, 8, 0, 0].map(u32::to_be_bytes).concat());
            data.extend([0, 1, 0, 10, 0, 0]);
            png_chunk(b"fcTL", &data)
        };
        let mut later = 2u32.to_be_bytes().to_vec();
        later.extend(png_data(&second, b"IDAT"));
        let animated = [
            first[..33].to_vec(),
            png_chunk(b"acTL", &[0, 0, 0, 2, 0, 0, 0, 0]),
            frame(0),
            png_chunk(b"IDAT", &png_data(&first, b"IDAT")),
            frame(1),
            png_chunk(b"fdAT", &later),
            png_chunk(b"IEND", &[]),
        ];
        let out = clean(ImageKind::Png, animated.concat()).await.unwrap();
        assert_eq!(out, first);

        let chunk = |kind: &[u8; 4], data: &[u8]| {
            let mut b = kind.to_vec();
            b.extend(u32::try_from(data.len()).unwrap().to_le_bytes());
            b.extend(data);
            b
        };
        let [first, second] = [1, 2].map(|seed| sample_image(ImageKind::Webp, seed));
        let frame = |webp: &[u8]| {
            let mut data = vec![0, 0, 0, 0, 0, 0, 15, 0, 0, 7, 0, 0, 100, 0, 0, 0];
            data.extend(&webp[12..]);
            chunk(b"ANMF", &data)
        };
        let body = [
            b"WEBP".to_vec(),
            chunk(b"VP8X", &[2, 0, 0, 0, 15, 0, 0, 7, 0, 0]),
            chunk(b"ANIM", &[0; 6]),
            frame(&first),
            frame(&second),
        ];
        let out = clean(ImageKind::Webp, chunk(b"RIFF", &body.concat())).await;
        assert_eq!(decoded(&out.unwrap()).to_rgb8(), decoded(&first).to_rgb8());
    }

    #[tokio::test]
    async fn an_image_over_4096_pixels_a_side_or_64_mib_decoded_is_refused() {
        for kind in KINDS {
            for (width, height) in [(4096, 1), (1, 4096)] {
                let image = encode(&DynamicImage::new_rgb8(width, height), kind).unwrap();
                let out = clean(kind, image).await.unwrap();
                assert_eq!(decoded(&out).width(), width, "{kind:?}");
            }
            for (width, height) in [(4097, 1), (1, 4097)] {
                let image = encode(&DynamicImage::new_rgb8(width, height), kind).unwrap();
                let err = clean(kind, image).await.unwrap_err();
                assert_eq!(err.code(), "unsupported_image", "{kind:?}");
                assert!(err.to_string().contains("too large"), "{kind:?}: {err}");
            }
        }
        // A few bytes whose header claims 4096 x 4096 pixels of eight bytes each.
        let small = encode(&DynamicImage::new_rgba16(1, 1), ImageKind::Png).unwrap();
        let mut header = [4096u32, 4096].map(u32::to_be_bytes).concat();
        header.extend(&png_data(&small, b"IHDR")[8..]);
        let mut bomb = small[..8].to_vec();
        bomb.extend(png_chunk(b"IHDR", &header));
        bomb.extend(&small[33..]);
        let err = clean(ImageKind::Png, bomb).await.unwrap_err();
        assert!(err.to_string().contains("too large"), "{err}");
    }

    #[test]
    fn an_image_that_grows_over_the_limit_is_halved_until_it_fits() {
        let mut state = 1u32;
        let noise = image::RgbImage::from_fn(700, 600, |_, _| {
            image::Rgb([0; 3].map(|_: u8| {
                state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                state.to_be_bytes()[0]
            }))
        });
        let large = encode(&noise.into(), ImageKind::Png).unwrap();
        assert!(large.len() as u64 > MAX_AVATAR_BYTES);
        let out = encoded_again(&large, ImageKind::Png).unwrap();
        assert!(out.len() as u64 <= MAX_AVATAR_BYTES);
        let out = decoded(&out);
        assert_eq!((out.width(), out.height()), (350, 300));
    }
}
