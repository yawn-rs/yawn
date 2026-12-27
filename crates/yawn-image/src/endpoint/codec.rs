use super::config::Format;
use fast_image_resize::images::Image as Raster;
use fast_image_resize::{FilterType, MulDiv, PixelType, ResizeAlg, ResizeOptions, Resizer};
use image::codecs::{png::PngDecoder, webp::WebPDecoder};
use image::{DynamicImage, ImageDecoder, ImageFormat, ImageReader, Limits};
use std::io::Cursor;

/// What the browser is sent
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Out {
    Format(Format),
    /// The browser takes none of the formats on offer: JPEG, or PNG for an image with transparency
    Plain,
}

impl Out {
    pub fn label(self) -> &'static str {
        match self {
            Out::Format(f) => f.label(),
            Out::Plain => "plain",
        }
    }
}

/// The first of `formats` the `Accept` header lists
pub fn negotiate(accept: &str, formats: &[Format]) -> Out {
    let accepts = |mime: &str| {
        accept.split(',').any(|part| part.split(';').next().unwrap_or("").trim() == mime)
    };
    formats.iter().copied().find(|f| accepts(f.mime())).map_or(Out::Plain, Out::Format)
}

#[derive(Debug)]
pub struct Made {
    pub bytes: Vec<u8>,
    pub mime: &'static str,
}

fn is_svg(bytes: &[u8]) -> bool {
    let head = String::from_utf8_lossy(&bytes[..bytes.len().min(512)]);
    let head = head.trim_start_matches('\u{feff}').trim_start();
    head.starts_with("<svg")
        || (head.starts_with("<?xml") && String::from_utf8_lossy(bytes).contains("<svg"))
}

/// The type of a source that is sent as it is: there is no decoder for AVIF, and a resized copy of an
/// animation would hold one frame of it
fn untouched(bytes: &[u8]) -> Option<&'static str> {
    if is_svg(bytes) {
        return Some("image/svg+xml");
    }
    if bytes.get(4..12).is_some_and(|b| b == b"ftypavif" || b == b"ftypavis") {
        return Some("image/avif");
    }
    match image::guess_format(bytes).ok()? {
        ImageFormat::Gif => Some("image/gif"),
        ImageFormat::Png => PngDecoder::new(Cursor::new(bytes))
            .and_then(|d| d.is_apng())
            .unwrap_or(false)
            .then_some("image/png"),
        ImageFormat::WebP => WebPDecoder::new(Cursor::new(bytes))
            .is_ok_and(|d| d.has_animation())
            .then_some("image/webp"),
        _ => None,
    }
}

/// The picture turned the way its EXIF orientation says it is to be shown
fn decode(bytes: &[u8]) -> Result<DynamicImage, String> {
    let mut reader =
        ImageReader::new(Cursor::new(bytes)).with_guessed_format().map_err(|e| e.to_string())?;
    let mut limits = Limits::default();
    limits.max_image_width = Some(20000);
    limits.max_image_height = Some(20000);
    limits.max_alloc = Some(768 << 20);
    reader.limits(limits);
    reader.format().ok_or("not an image it can read")?;
    let mut decoder = reader.into_decoder().map_err(|e| e.to_string())?;
    if decoder.total_bytes() > 768 << 20 {
        return Err("the image is too large".into());
    }
    let orientation = decoder.orientation().map_err(|e| e.to_string())?;
    let mut image = DynamicImage::from_decoder(decoder).map_err(|e| e.to_string())?;
    image.apply_orientation(orientation);
    Ok(image)
}

fn resized(image: &DynamicImage, width: u32) -> Result<(Vec<u8>, u32, u32, bool), String> {
    let (w, h) = (image.width(), image.height());
    let rgba = image.to_rgba8();
    let alpha = image.color().has_alpha() && rgba.pixels().any(|p| p[3] < 255);
    let tw = width.min(w).max(1);
    let th = ((u64::from(h) * u64::from(tw) + u64::from(w) / 2) / u64::from(w)).max(1) as u32;
    if tw == w {
        return Ok((rgba.into_raw(), w, h, alpha));
    }
    let mut src =
        Raster::from_vec_u8(w, h, rgba.into_raw(), PixelType::U8x4).map_err(|e| e.to_string())?;
    let mut dst = Raster::new(tw, th, PixelType::U8x4);
    let mul = MulDiv::default();
    if alpha {
        mul.multiply_alpha_inplace(&mut src).map_err(|e| e.to_string())?;
    }
    let options = ResizeOptions::new().resize_alg(ResizeAlg::Convolution(FilterType::Lanczos3));
    Resizer::new().resize(&src, &mut dst, &options).map_err(|e| e.to_string())?;
    if alpha {
        mul.divide_alpha_inplace(&mut dst).map_err(|e| e.to_string())?;
    }
    Ok((dst.into_vec(), tw, th, alpha))
}

fn rgb_of(rgba: &[u8]) -> Vec<u8> {
    rgba.as_chunks::<4>().0.iter().flat_map(|p| [p[0], p[1], p[2]]).collect()
}

fn encode(rgba: &[u8], w: u32, h: u32, alpha: bool, out: Out, quality: u8) -> Result<Made, String> {
    match out {
        Out::Format(Format::Webp) => {
            let data = if alpha {
                webp::Encoder::from_rgba(rgba, w, h).encode(f32::from(quality)).to_vec()
            } else {
                webp::Encoder::from_rgb(&rgb_of(rgba), w, h).encode(f32::from(quality)).to_vec()
            };
            Ok(Made { bytes: data, mime: "image/webp" })
        }
        #[cfg(feature = "avif")]
        Out::Format(Format::Avif) => {
            let pixels: Vec<rgb::RGBA8> = rgba
                .as_chunks::<4>()
                .0
                .iter()
                .map(|p| rgb::RGBA8::new(p[0], p[1], p[2], p[3]))
                .collect();
            let img = ravif::Img::new(pixels.as_slice(), w as usize, h as usize);
            let done = ravif::Encoder::new()
                .with_quality(f32::from(quality))
                .with_speed(6)
                .encode_rgba(img)
                .map_err(|e| e.to_string())?;
            Ok(Made { bytes: done.avif_file, mime: "image/avif" })
        }
        #[cfg(not(feature = "avif"))]
        Out::Format(Format::Avif) => Err("AVIF is not built in".into()),
        Out::Plain if alpha => {
            let mut bytes = Vec::new();
            image::codecs::png::PngEncoder::new(&mut bytes)
                .write_image(rgba, w, h, image::ExtendedColorType::Rgba8)
                .map_err(|e| e.to_string())?;
            Ok(Made { bytes, mime: "image/png" })
        }
        Out::Plain => {
            let mut bytes = Vec::new();
            image::codecs::jpeg::JpegEncoder::new_with_quality(&mut bytes, quality)
                .write_image(&rgb_of(rgba), w, h, image::ExtendedColorType::Rgb8)
                .map_err(|e| e.to_string())?;
            Ok(Made { bytes, mime: "image/jpeg" })
        }
    }
}

use image::ImageEncoder;

/// `bytes` made `width` wide (never wider than they are) in the format `out`. SVG, AVIF and animated
/// images are sent as they are.
pub fn make(bytes: &[u8], width: u32, quality: u8, out: Out) -> Result<Made, String> {
    if let Some(mime) = untouched(bytes) {
        return Ok(Made { bytes: bytes.to_vec(), mime });
    }
    let image = decode(bytes)?;
    let (rgba, w, h, alpha) = resized(&image, width)?;
    encode(&rgba, w, h, alpha, out, quality)
}

/// A copy a few pixels wide for the page to show until the image has loaded: a data URI
pub fn blur(bytes: &[u8]) -> Result<String, String> {
    use base64::Engine;
    if untouched(bytes).is_some() {
        return Err("no placeholder for this format".into());
    }
    let image = decode(bytes)?;
    let (rgba, w, h, alpha) = resized(&image, 16)?;
    let made = encode(&rgba, w, h, alpha, Out::Format(Format::Webp), 40)?;
    Ok(format!(
        "data:{};base64,{}",
        made.mime,
        base64::engine::general_purpose::STANDARD.encode(made.bytes)
    ))
}

#[cfg(test)]
pub fn sample(w: u32, h: u32, alpha: bool) -> Vec<u8> {
    let mut img = image::RgbaImage::new(w, h);
    for (x, y, p) in img.enumerate_pixels_mut() {
        *p = image::Rgba([
            (x * 255 / w) as u8,
            (y * 255 / h) as u8,
            90,
            if alpha && x < w / 2 { 0 } else { 255 },
        ]);
    }
    let mut out = Vec::new();
    let image = DynamicImage::ImageRgba8(img);
    image.write_to(&mut Cursor::new(&mut out), ImageFormat::Png).unwrap();
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dims(bytes: &[u8]) -> (u32, u32) {
        let i = image::load_from_memory(bytes).unwrap();
        (i.width(), i.height())
    }

    #[test]
    fn the_first_accepted_format_wins() {
        let both = [Format::Avif, Format::Webp];
        assert_eq!(negotiate("image/avif,image/webp,*/*", &both), Out::Format(Format::Avif));
        assert_eq!(negotiate("image/webp,image/*;q=0.8", &both), Out::Format(Format::Webp));
        assert_eq!(negotiate("image/png,*/*;q=0.5", &both), Out::Plain);
        assert_eq!(negotiate("", &[Format::Webp]), Out::Plain);
    }

    #[test]
    fn an_image_is_resized_in_proportion_and_never_enlarged() {
        let png = sample(400, 200, false);
        let made = make(&png, 100, 75, Out::Format(Format::Webp)).unwrap();
        assert_eq!(made.mime, "image/webp");
        assert_eq!(dims(&made.bytes), (100, 50));
        assert_eq!(
            dims(&make(&png, 960, 75, Out::Format(Format::Webp)).unwrap().bytes),
            (400, 200)
        );
    }

    #[cfg(feature = "avif")]
    #[test]
    fn avif_is_made_when_it_is_built_in() {
        let made = make(&sample(64, 32, false), 32, 60, Out::Format(Format::Avif)).unwrap();
        assert_eq!(made.mime, "image/avif");
        assert_eq!(&made.bytes[4..12], b"ftypavif");
    }

    #[test]
    fn transparency_is_kept() {
        let png = sample(64, 64, true);
        let webp = make(&png, 32, 75, Out::Format(Format::Webp)).unwrap();
        assert!(image::load_from_memory(&webp.bytes).unwrap().color().has_alpha());
        let plain = make(&png, 32, 75, Out::Plain).unwrap();
        assert_eq!(plain.mime, "image/png");
        let opaque = make(&sample(64, 64, false), 32, 75, Out::Plain).unwrap();
        assert_eq!(opaque.mime, "image/jpeg");
    }

    #[test]
    fn svg_and_unreadable_bytes() {
        let svg = br#"<?xml version="1.0"?><svg xmlns="http://www.w3.org/2000/svg"/>"#;
        let made = make(svg, 100, 75, Out::Plain).unwrap();
        assert_eq!((made.mime, made.bytes.as_slice()), ("image/svg+xml", &svg[..]));
        assert!(make(b"not an image", 100, 75, Out::Plain).is_err());
    }

    /// A JPEG 40 wide and 20 high that says it is to be turned a quarter
    fn sideways() -> Vec<u8> {
        let mut jpeg = Vec::new();
        DynamicImage::new_rgb8(40, 20)
            .write_to(&mut Cursor::new(&mut jpeg), ImageFormat::Jpeg)
            .unwrap();
        // APP1: a little-endian TIFF with one entry, orientation = 6
        let exif = b"Exif\0\0II*\0\x08\0\0\0\x01\0\x12\x01\x03\0\x01\0\0\0\x06\0\0\0\0\0\0\0";
        let mut segment = vec![0xff, 0xe1];
        segment.extend((exif.len() as u16 + 2).to_be_bytes());
        segment.extend(exif);
        jpeg.splice(2..2, segment);
        jpeg
    }

    #[test]
    fn a_photo_is_turned_the_way_its_exif_says() {
        let made = make(&sideways(), 10, 75, Out::Plain).unwrap();
        assert_eq!(dims(&made.bytes), (10, 20));
    }

    fn chunk(name: &[u8; 4], data: &[u8]) -> Vec<u8> {
        let mut out = name.to_vec();
        out.extend((data.len() as u32).to_le_bytes());
        out.extend(data);
        out.resize(out.len() + data.len() % 2, 0);
        out
    }

    fn animated_webp() -> Vec<u8> {
        let still = webp::Encoder::from_rgb(&[9; 4 * 4 * 3], 4, 4).encode(80.0).to_vec();
        let mut frame = vec![0, 0, 0, 0, 0, 0, 3, 0, 0, 3, 0, 0, 100, 0, 0, 0];
        frame.extend(&still[12..]);
        let mut body = b"WEBP".to_vec();
        body.extend(chunk(b"VP8X", &[0x02, 0, 0, 0, 3, 0, 0, 3, 0, 0]));
        body.extend(chunk(b"ANIM", &[0; 6]));
        body.extend(chunk(b"ANMF", &frame));
        body.extend(chunk(b"ANMF", &frame));
        chunk(b"RIFF", &body)
    }

    fn animated_png() -> Vec<u8> {
        let mut png = sample(4, 4, false);
        let mut actl = b"acTL".to_vec();
        actl.extend([0, 0, 0, 1, 0, 0, 0, 0]);
        let crc = !actl.iter().fold(!0u32, |c, b| {
            (0..8).fold(c ^ u32::from(*b), |c, _| (c >> 1) ^ (0xedb8_8320 & (c & 1).wrapping_neg()))
        });
        let mut whole = 8u32.to_be_bytes().to_vec();
        whole.extend(actl);
        whole.extend(crc.to_be_bytes());
        // after the signature and IHDR
        png.splice(33..33, whole);
        png
    }

    #[test]
    fn animations_and_avif_are_sent_as_they_are() {
        let avif = b"\0\0\0\x1cftypavif\0\0\0\0rest".to_vec();
        for (source, mime) in
            [(animated_webp(), "image/webp"), (animated_png(), "image/png"), (avif, "image/avif")]
        {
            let made = make(&source, 2, 75, Out::Format(Format::Webp)).unwrap();
            assert_eq!((made.mime, made.bytes), (mime, source));
        }
    }

    #[test]
    fn the_placeholder_is_small() {
        let data = blur(&sample(400, 300, false)).unwrap();
        assert!(data.starts_with("data:image/webp;base64,"));
        assert!(data.len() < 600, "{}", data.len());
    }
}
