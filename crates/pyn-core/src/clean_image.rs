//! Cleaning an uploaded image: it is decoded in full and encoded again, so nothing of the file but its pixels is stored
//! and served.

use std::io::Cursor;

use image::codecs::jpeg::JpegEncoder;
use image::codecs::png::{CompressionType, FilterType, PngEncoder};
use image::codecs::webp::WebPEncoder;
use image::error::DecodingError;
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
    let bytes = match kind {
        ImageKind::Webp => sound_webp(bytes)
            .ok_or_else(|| ImageError::Decoding(DecodingError::from_format_hint(format.into())))?,
        ImageKind::Png | ImageKind::Jpeg => bytes,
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

/// The WebP `bytes` up to the end its header gives. `None` when a chunk claims more bytes than there are, or a lossy frame
/// is not of the size its canvas or its animation frame has: the decoder allocates both as claimed, whatever the limits.
fn sound_webp(bytes: &[u8]) -> Option<&[u8]> {
    // Without this chunk there is one frame, whose own size is the one the limits are checked against.
    if bytes.get(12..16) != Some(b"VP8X".as_slice()) {
        return Some(bytes);
    }
    let end = usize::try_from(number(bytes.get(4..8)?)).ok()?;
    let end = end.saturating_add(8);
    let bytes = bytes.get(..end).unwrap_or(bytes);
    let chunks = webp_chunks(bytes.get(12..)?)?;
    let canvas = size_at(chunks.first()?.1, 4)?;
    for (kind, data) in chunks {
        if kind == b"VP8 " && lossy_size(data)? != canvas {
            return None;
        }
        if kind != b"ANMF" {
            continue;
        }
        let frame = size_at(data, 6)?;
        if frame.0 > canvas.0 || frame.1 > canvas.1 {
            return None;
        }
        let mut after_alpha = false;
        for (kind, data) in webp_chunks(data.get(16..)?)? {
            // The decoder takes what follows an alpha chunk for a lossy frame, whatever it is called.
            if (kind == b"VP8 " || after_alpha) && lossy_size(data)? != frame {
                return None;
            }
            after_alpha = kind == b"ALPH";
        }
    }
    Some(bytes)
}

/// The chunks in `bytes`, each with its name and data; `None` when one claims more bytes than are left.
fn webp_chunks(mut bytes: &[u8]) -> Option<Vec<(&[u8], &[u8])>> {
    let mut chunks = Vec::new();
    while let Some((header, rest)) = bytes.split_at_checked(8) {
        let (kind, size) = header.split_at_checked(4)?;
        let size = usize::try_from(number(size)).ok()?;
        chunks.push((kind, rest.get(..size)?));
        bytes = rest.get(size + size % 2..).unwrap_or_default();
    }
    Some(chunks)
}

/// The width and height at `at` of a chunk that stores each less one in three bytes.
fn size_at(data: &[u8], at: usize) -> Option<(u32, u32)> {
    let side = |at: usize| Some(number(data.get(at..at + 3)?) + 1);
    Some((side(at)?, side(at + 3)?))
}

/// The width and height in the header of a lossy frame.
fn lossy_size(frame: &[u8]) -> Option<(u32, u32)> {
    let side = |at: usize| Some(number(frame.get(at..at + 2)?) & 0x3FFF);
    Some((side(6)?, side(8)?))
}

/// A little-endian number of at most four bytes.
fn number(bytes: &[u8]) -> u32 {
    let digits = bytes.iter().rev();
    digits.fold(0, |number, &byte| (number << 8) | u32::from(byte))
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

    fn webp_chunk(kind: &[u8; 4], data: &[u8]) -> Vec<u8> {
        let mut chunk = kind.to_vec();
        chunk.extend(u32::try_from(data.len()).unwrap().to_le_bytes());
        chunk.extend(data);
        chunk.resize(chunk.len().next_multiple_of(2), 0);
        chunk
    }

    /// Two sides of at most 256 pixels, as `VP8X` and `ANMF` store them.
    fn webp_size((width, height): (u32, u32)) -> [u8; 6] {
        let [width, height] = [width, height].map(|side| u8::try_from(side - 1).unwrap());
        [width, 0, 0, height, 0, 0]
    }

    /// A WebP with a `VP8X` header, and an `ANIM` chunk where `flags` (2) say that it is animated.
    fn webp(canvas: (u32, u32), flags: u8, chunks: &[u8]) -> Vec<u8> {
        let mut body = b"WEBP".to_vec();
        let header = [&[flags, 0, 0, 0][..], &webp_size(canvas)].concat();
        body.extend(webp_chunk(b"VP8X", &header));
        if flags & 2 != 0 {
            body.extend(webp_chunk(b"ANIM", &[0; 6]));
        }
        body.extend(chunks);
        webp_chunk(b"RIFF", &body)
    }

    fn webp_frame(size: (u32, u32), chunks: &[u8]) -> Vec<u8> {
        let header = [&[0; 6][..], &webp_size(size), &[100, 0, 0, 0]].concat();
        webp_chunk(b"ANMF", &[&header, chunks].concat())
    }

    /// The data of a lossy frame of 2 x 2 red pixels whose header gives `side` for both sides.
    fn lossy(side: u16) -> Vec<u8> {
        let mut frame = vec![0xD0, 0x01, 0x00, 0x9D, 0x01, 0x2A];
        frame.extend([side, side].map(u16::to_le_bytes).concat());
        frame.extend([
            0x02, 0x00, 0x34, 0x25, 0xA0, 0x02, 0x74, 0xBA, 0x01, 0xF8, 0x00, 0x03, 0xB0, 0x00,
            0xFE, 0xF0, 0xC4, 0x0B, 0xFF, 0x20, 0xB9, 0x61, 0x75, 0xC8, 0xD7, 0xFF, 0x20, 0x3F,
            0xE4, 0x07, 0xFC, 0x80, 0xFF, 0xF8, 0xF2, 0x00, 0x00, 0x00,
        ]);
        frame
    }

    /// `bytes` is refused before the decoder sees it, and the upload with it.
    async fn refused_unread(bytes: Vec<u8>, case: &str) {
        assert_eq!(sound_webp(&bytes), None, "{case}");
        let err = clean(ImageKind::Webp, bytes).await.unwrap_err();
        assert_eq!(err.code(), "unsupported_image", "{case}");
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

        let [first, second] = [1, 2].map(|seed| sample_image(ImageKind::Webp, seed));
        let frame = |webp: &[u8]| webp_frame((16, 8), &webp[12..]);
        let animated = webp((16, 8), 2, &[frame(&first), frame(&second)].concat());
        let out = clean(ImageKind::Webp, animated).await;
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

    #[tokio::test]
    async fn a_webp_chunk_that_claims_more_bytes_than_there_are_is_refused_unread() {
        let picture = webp_chunk(b"VP8 ", &lossy(2));
        let mut endless = webp_chunk(b"EXIF", &[]);
        endless[4..].copy_from_slice(&0xFFFF_FFF0u32.to_le_bytes());

        let still = webp((2, 2), 8, &[picture.clone(), endless.clone()].concat());
        refused_unread(still, "behind a still frame").await;
        let frame = webp_frame((2, 2), &[picture.clone(), endless.clone()].concat());
        refused_unread(webp((2, 2), 2, &frame), "in an animation frame").await;

        // Behind the end the header gives it is no part of the image, and is dropped.
        let mut appended = webp((2, 2), 0, &picture);
        appended.extend(endless);
        let out = decoded(&clean(ImageKind::Webp, appended).await.unwrap()).to_rgb8();
        assert!(out.pixels().all(|p| p[0] > 200 && p[1] < 50), "{out:?}");
    }

    #[tokio::test]
    async fn a_lossy_webp_frame_of_another_size_than_it_should_have_is_refused_unread() {
        let alpha = webp_chunk(b"ALPH", &[0, 255, 255, 255, 255]);
        for side in [2, 3, 16383] {
            let picture = webp_chunk(b"VP8 ", &lossy(side));
            let with_alpha = [alpha.clone(), picture.clone()].concat();
            let cases = [
                ("still", webp((2, 2), 0, &picture)),
                ("still with alpha", webp((2, 2), 16, &with_alpha)),
                ("animated", webp((4, 4), 2, &webp_frame((2, 2), &picture))),
                (
                    "animated with alpha",
                    webp((4, 4), 18, &webp_frame((2, 2), &with_alpha)),
                ),
            ];
            for (case, bytes) in cases {
                if side == 2 {
                    let out = clean(ImageKind::Webp, bytes).await.unwrap();
                    assert!(decoded(&out).to_rgb8()[(1, 1)][0] > 200, "{case}");
                } else {
                    refused_unread(bytes, &format!("{case}, {side} pixels a side")).await;
                }
            }
        }

        // The decoder reads a frame here too: under another name, and in an animation frame of a still image.
        let renamed = [alpha, webp_chunk(b"NONE", &lossy(16383))].concat();
        let renamed = webp((2, 2), 18, &webp_frame((2, 2), &renamed));
        refused_unread(renamed, "under another name").await;
        let large = webp_frame((200, 200), &webp_chunk(b"VP8 ", &lossy(200)));
        refused_unread(webp((2, 2), 0, &large), "larger than the canvas").await;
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
