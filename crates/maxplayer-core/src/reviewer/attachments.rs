//! Screening one team attachment (`docs/specs/team-attachment-send-fetch.md` §5.4): decide by
//! type and size before downloading, download the blob from the configured relay with the
//! reviewer's own strict Blossom auth, verify it, then screen it by type:
//! - images: up to 4 frames, prepared within TypeSafe's limits, sent as `multipart/form-data`;
//! - PDF: all text an agent's reader could see (content streams and every string in the object
//!   tree) through the text path, and up to 8 embedded raster images through the image path;
//! - UTF-8 text files through the text path.
//!
//! Everything else is `unsupported_input` without a download. A part that cannot be read is never
//! treated as empty: it fails closed.
use super::*;
use crate::team_attachments::{self as ta, Class, Imeta, Sniff};
use ::image::{AnimationDecoder, DynamicImage, ImageDecoder, ImageFormat, RgbImage};
use std::io::{Cursor, Read, Seek, Write};

/// One attachment review's own budget: download, preparation and every provider call (§5.4).
pub(super) const BUDGET: Duration = Duration::from_secs(120);
const IMAGE_CAP: u64 = 50 * 1024 * 1024;
const PDF_CAP: u64 = 50 * 1024 * 1024;
const TEXT_CAP: u64 = 2_000_000;
/// Extracted PDF text over this is `input_too_large`.
const MAX_TEXT_BYTES: usize = 2_000_000;
const MAX_PIXELS: u64 = 40_000_000;
const MAX_ALLOC: u64 = 512 * 1024 * 1024;
const MAX_FRAMES: usize = 4;
const MAX_ANIMATION_FRAMES: usize = 2_000;
const MAX_PDF_IMAGES: usize = 8;
const REQUEST_IMAGES: usize = 4;
const REQUEST_IMAGE_BYTES: usize = 12 * 1024 * 1024;
const PNG_LIMIT: usize = 4 * 1024 * 1024;
const MAX_SIDE: u32 = 1568;
const MIN_SIDE: u32 = 280;
/// Inflated bytes all of a PDF's zlib streams may produce, checked before any parser runs.
const PDF_INFLATE_BUDGET: u64 = 256 * 1024 * 1024;

/// The codes an attachment verdict may carry; anything else from a helper is an availability
/// problem.
pub(super) fn error_code(code: &str) -> String {
    match code {
        "invalid_subject" | "unsupported_input" | "input_too_large" | "input_integrity"
        | "input_unavailable" | "provider_unavailable" | "provider_rejected" | "provider_timeout"
        | "invalid_response" | "provider_model_changed" => code.into(),
        _ => "input_unavailable".into(),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Route {
    Image,
    Pdf,
    Text,
}

/// Step 1: the screening path and its cap, from `m` and `size` alone.
fn route(imeta: &Imeta) -> Result<Route, &'static str> {
    let (route, cap) = match imeta.mime.as_str() {
        "image/png" | "image/jpeg" | "image/gif" | "image/webp" => (Route::Image, IMAGE_CAP),
        "application/pdf" => (Route::Pdf, PDF_CAP),
        // The relay stores un-sniffable files (text, source, CSV, JSON) as octet-stream.
        "application/octet-stream" | "application/json" => (Route::Text, TEXT_CAP),
        m if m.starts_with("text/") => (Route::Text, TEXT_CAP),
        _ => return Err("unsupported_input"),
    };
    if imeta.size > cap {
        return Err("input_too_large");
    }
    Ok(route)
}

/// One prepared image for the provider.
#[derive(Debug, Clone)]
pub(super) struct Frame {
    bytes: Vec<u8>,
    mime: &'static str,
}

#[derive(Default)]
struct Prepared {
    text: Option<String>,
    frames: Vec<Frame>,
}

pub(super) async fn screen(
    config: &ServiceConfig,
    keys: &Keys,
    provider: &TypeSafe,
    bundle: &crate::review::team::Request,
    deadline: tokio::time::Instant,
) -> Result<(Review, String), String> {
    let subject = &bundle.subject;
    let x = subject.commit.clone().ok_or("invalid_subject")?;
    let message = bundle.message.as_ref().ok_or("invalid_subject")?;
    let imetas = bundle.attachment_imetas()?;
    if !imetas.iter().all(|i| ta::is_local_media_url(&i.url, &config.relay, &x)) {
        return Err("invalid_subject".into());
    }
    let first = imetas[0].clone();
    let route = route(&first)?;
    let context = json!({
        "message": message.content,
        "author": message.pubkey.to_hex(),
        "filenames": imetas.iter().filter_map(|i| i.filename.clone()).collect::<Vec<_>>(),
        "mime": first.mime,
        "size": first.size,
    });
    let file = download(config, keys, &first, deadline).await?;
    let std_deadline = deadline.into_std();
    let mime = first.mime.clone();
    let prepared = tokio::task::spawn_blocking(move || {
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| prepare(route, file, &mime, std_deadline)))
            .unwrap_or_else(|_| Err("unsupported_input".into()))
    })
    .await
    .map_err(|_| "input_unavailable")??;
    let mut worst: Option<(Review, String)> = None;
    let mut take = |result: (Review, String)| -> Result<(), String> {
        match &mut worst {
            Some((w, model)) => {
                if *model != result.1 {
                    return Err("provider_model_changed".into());
                }
                if result.0.results[0].probabilities["unsafe"] > w.results[0].probabilities["unsafe"] {
                    *w = result.0;
                }
            }
            None => worst = Some(result),
        }
        Ok(())
    };
    if let Some(text) = prepared.text {
        let plan = text_plan(&context, subject, text, &config.model, std_deadline).await?;
        take(plan.classify(provider, subject, deadline).await?)?;
    }
    for batch in pack(&prepared.frames) {
        let (content_type, body) = image_request(&context, batch, &config.model)?;
        take(provider.classify_images_until(subject, &body, &content_type, deadline).await?)?;
    }
    worst.ok_or_else(|| "invalid_input".into())
}

/// Worker tests serve media from a local fixture instead of the test relay's origin.
#[cfg(test)]
pub(super) static TEST_MEDIA_ORIGIN: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);

fn media_origin(relay: &str) -> Option<String> {
    #[cfg(test)]
    if let Some(origin) = TEST_MEDIA_ORIGIN.lock().ok().and_then(|g| g.clone()) {
        return Some(origin);
    }
    ta::media_origin(relay)
}

/// Step 2: the blob from the configured relay only, streamed into a private spool, cut off at the
/// declared size, then checked for hash, length and type.
async fn download(
    config: &ServiceConfig,
    keys: &Keys,
    imeta: &Imeta,
    deadline: tokio::time::Instant,
) -> Result<std::fs::File, String> {
    use sha2::{Digest, Sha256};
    let origin = media_origin(&config.relay).ok_or("input_unavailable")?;
    let ext = imeta.url.rsplit('.').next().unwrap_or("bin");
    let url = format!("{origin}/media/{}.{ext}", imeta.sha256);
    let auth = ta::blossom_auth(keys, ta::Verb::Get, &imeta.sha256, &config.relay)
        .map_err(|_| "input_unavailable")?;
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(5))
        .build()
        .map_err(|_| "input_unavailable")?;
    let fetch = async {
        let mut response = client
            .get(&url)
            .header("authorization", auth)
            .send()
            .await
            .map_err(|_| "input_unavailable")?;
        // 401/403: the reviewer key is not a relay member (an operator problem, §8).
        if !response.status().is_success() {
            return Err("input_unavailable");
        }
        let mut file = private_spool().map_err(|_| "input_unavailable")?;
        let (mut hash, mut len) = (Sha256::new(), 0u64);
        while let Some(chunk) = response.chunk().await.map_err(|_| "input_unavailable")? {
            len += chunk.len() as u64;
            if len > imeta.size {
                return Err("input_integrity");
            }
            hash.update(&chunk);
            file.write_all(&chunk).map_err(|_| "input_unavailable")?;
        }
        if len != imeta.size || hex::encode(hash.finalize()) != imeta.sha256 {
            return Err("input_integrity");
        }
        Ok(file)
    };
    let mut file = tokio::time::timeout_at(deadline, fetch)
        .await
        .map_err(|_| "input_unavailable")??;
    file.rewind().map_err(|_| "input_unavailable")?;
    let mut head = Vec::with_capacity(ta::SNIFF_BYTES);
    (&mut file).take(ta::SNIFF_BYTES as u64).read_to_end(&mut head).map_err(|_| "input_unavailable")?;
    file.rewind().map_err(|_| "input_unavailable")?;
    if !sniff_matches(&head, &imeta.mime) {
        return Err("input_integrity".into());
    }
    Ok(file)
}

/// The re-sniffed bytes must classify to `m` (§5.4 step 2): the same image MIME, a PDF for a PDF,
/// and a `file` for everything screened as text.
fn sniff_matches(head: &[u8], mime: &str) -> bool {
    match ta::classify(head) {
        Sniff::Accepted { class: Class::Image, mime: sniffed } => sniffed == mime,
        Sniff::Accepted { class: Class::File, mime: sniffed } => {
            Class::of_mime(mime) == Class::File && (sniffed == mime || mime != "application/pdf")
        }
        _ => false,
    }
}

fn prepare(route: Route, mut file: std::fs::File, mime: &str, deadline: std::time::Instant) -> Result<Prepared, String> {
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes).map_err(|_| "input_unavailable")?;
    match route {
        Route::Image => Ok(Prepared { text: None, frames: image_frames(&bytes, mime, deadline)? }),
        Route::Pdf => pdf(&bytes, deadline),
        Route::Text => {
            if bytes.contains(&0) {
                return Err("unsupported_input".into());
            }
            let text = String::from_utf8(bytes).map_err(|_| "unsupported_input")?;
            Ok(Prepared { text: Some(text), frames: vec![] })
        }
    }
}

fn check_deadline(deadline: std::time::Instant) -> Result<(), String> {
    if std::time::Instant::now() >= deadline { Err("input_unavailable".into()) } else { Ok(()) }
}

fn limits() -> ::image::Limits {
    let mut limits = ::image::Limits::default();
    limits.max_alloc = Some(MAX_ALLOC);
    limits
}

fn check_pixels(width: u32, height: u32) -> Result<(), String> {
    if width == 0 || height == 0 {
        return Err("unsupported_input".into());
    }
    if width as u64 * height as u64 > MAX_PIXELS {
        return Err("input_too_large".into());
    }
    Ok(())
}

/// Evenly spaced frame indices, first and last included.
fn sample(count: usize) -> Vec<usize> {
    if count <= MAX_FRAMES {
        return (0..count).collect();
    }
    let mut picks: Vec<usize> =
        (0..MAX_FRAMES).map(|i| (i * (count - 1) + (MAX_FRAMES - 1) / 2) / (MAX_FRAMES - 1)).collect();
    picks.dedup();
    picks
}

/// Up to 4 frames of an image, each prepared for the provider (§5.4 step 3).
fn image_frames(bytes: &[u8], mime: &str, deadline: std::time::Instant) -> Result<Vec<Frame>, String> {
    let animated = match mime {
        "image/gif" => {
            let decoder = ::image::codecs::gif::GifDecoder::new(Cursor::new(bytes)).map_err(|_| "unsupported_input")?;
            let (w, h) = decoder.dimensions();
            check_pixels(w, h)?;
            Some(())
        }
        "image/webp" => {
            let decoder = ::image::codecs::webp::WebPDecoder::new(Cursor::new(bytes)).map_err(|_| "unsupported_input")?;
            let (w, h) = decoder.dimensions();
            check_pixels(w, h)?;
            decoder.has_animation().then_some(())
        }
        _ => None,
    };
    let images: Vec<DynamicImage> = if animated.is_some() {
        fn frames<'a>(bytes: &'a [u8], mime: &str) -> Result<::image::Frames<'a>, String> {
            Ok(match mime {
                "image/gif" => ::image::codecs::gif::GifDecoder::new(Cursor::new(bytes))
                    .map_err(|_| "unsupported_input")?
                    .into_frames(),
                _ => ::image::codecs::webp::WebPDecoder::new(Cursor::new(bytes))
                    .map_err(|_| "unsupported_input")?
                    .into_frames(),
            })
        }
        // First pass counts, second keeps the sampled frames: nothing else is held in memory.
        let mut count = 0usize;
        for frame in frames(bytes, mime)? {
            check_deadline(deadline)?;
            frame.map_err(|_| "unsupported_input")?;
            count += 1;
            if count > MAX_ANIMATION_FRAMES {
                return Err("input_too_large".into());
            }
        }
        let picks = sample(count);
        let mut kept = Vec::new();
        for (i, frame) in frames(bytes, mime)?.enumerate() {
            check_deadline(deadline)?;
            let frame = frame.map_err(|_| "unsupported_input")?;
            if picks.contains(&i) {
                kept.push(DynamicImage::ImageRgba8(frame.into_buffer()));
            }
            if i >= *picks.last().unwrap_or(&0) {
                break;
            }
        }
        kept
    } else {
        let format = match mime {
            "image/png" => ImageFormat::Png,
            "image/jpeg" => ImageFormat::Jpeg,
            "image/gif" => ImageFormat::Gif,
            "image/webp" => ImageFormat::WebP,
            _ => return Err("unsupported_input".into()),
        };
        vec![decode_still(bytes, format)?]
    };
    let mut out = Vec::new();
    for image in images {
        check_deadline(deadline)?;
        out.extend(prepare_frame(image)?);
    }
    Ok(out)
}

/// A still image, with its EXIF orientation applied first (a safeguard: the relay refuses images
/// that carry metadata).
fn decode_still(bytes: &[u8], format: ImageFormat) -> Result<DynamicImage, String> {
    let mut reader = ::image::ImageReader::with_format(Cursor::new(bytes), format);
    reader.limits(limits());
    let mut decoder = reader.into_decoder().map_err(|_| "unsupported_input")?;
    let (w, h) = decoder.dimensions();
    check_pixels(w, h)?;
    let orientation = decoder.orientation().map_err(|_| "unsupported_input")?;
    let mut image = DynamicImage::from_decoder(decoder).map_err(|e| match e {
        ::image::ImageError::Limits(_) => "input_too_large",
        _ => "unsupported_input",
    })?;
    image.apply_orientation(orientation);
    Ok(image)
}

/// One decoded image to one or two provider images: flattened on white and, when any pixel is
/// transparent, also on black; scaled to at most 1568 px a side; padded (never scaled up) with
/// mid-grey to at least 280; PNG, or baseline JPEG at quality 90 when the PNG is over 4 MiB.
fn prepare_frame(image: DynamicImage) -> Result<Vec<Frame>, String> {
    let rgba = image.to_rgba8();
    let transparent = rgba.pixels().any(|p| p[3] < 255);
    let backgrounds: &[u8] = if transparent { &[255, 0] } else { &[255] };
    let mut frames = Vec::new();
    for &bg in backgrounds {
        let mut rgb = RgbImage::new(rgba.width(), rgba.height());
        for (x, y, p) in rgba.enumerate_pixels() {
            let a = p[3] as u32;
            let mix = |c: u8| ((c as u32 * a + bg as u32 * (255 - a)) / 255) as u8;
            rgb.put_pixel(x, y, ::image::Rgb([mix(p[0]), mix(p[1]), mix(p[2])]));
        }
        frames.push(encode(fit(rgb))?);
    }
    Ok(frames)
}

fn fit(rgb: RgbImage) -> RgbImage {
    let (w, h) = rgb.dimensions();
    let longest = w.max(h);
    let rgb = if longest > MAX_SIDE {
        let scale = MAX_SIDE as f64 / longest as f64;
        let (nw, nh) = (((w as f64 * scale).round() as u32).max(1), ((h as f64 * scale).round() as u32).max(1));
        ::image::imageops::resize(&rgb, nw.min(MAX_SIDE), nh.min(MAX_SIDE), ::image::imageops::FilterType::Lanczos3)
    } else {
        rgb
    };
    let (w, h) = rgb.dimensions();
    if w >= MIN_SIDE && h >= MIN_SIDE {
        return rgb;
    }
    let mut canvas = RgbImage::from_pixel(w.max(MIN_SIDE), h.max(MIN_SIDE), ::image::Rgb([128, 128, 128]));
    let (dx, dy) = ((canvas.width() - w) / 2, (canvas.height() - h) / 2);
    ::image::imageops::overlay(&mut canvas, &rgb, dx as i64, dy as i64);
    canvas
}

fn encode(rgb: RgbImage) -> Result<Frame, String> {
    let mut png = Vec::new();
    DynamicImage::ImageRgb8(rgb.clone())
        .write_to(&mut Cursor::new(&mut png), ImageFormat::Png)
        .map_err(|_| "unsupported_input")?;
    if png.len() <= PNG_LIMIT {
        return Ok(Frame { bytes: png, mime: "image/png" });
    }
    // Baseline JPEG; quality 75 only if 90 would not fit one request on its own.
    for quality in [90, 75] {
        let mut jpeg = Vec::new();
        ::image::codecs::jpeg::JpegEncoder::new_with_quality(&mut jpeg, quality)
            .encode_image(&rgb)
            .map_err(|_| "unsupported_input")?;
        if jpeg.len() <= REQUEST_IMAGE_BYTES {
            return Ok(Frame { bytes: jpeg, mime: "image/jpeg" });
        }
    }
    Err("input_too_large".into())
}

/// Frames in order, at most 4 images and 12 MiB of image bytes per request (§5.4).
fn pack(frames: &[Frame]) -> Vec<&[Frame]> {
    let mut batches = Vec::new();
    let (mut start, mut bytes) = (0usize, 0usize);
    for (i, frame) in frames.iter().enumerate() {
        let full = i - start == REQUEST_IMAGES || (i > start && bytes + frame.bytes.len() > REQUEST_IMAGE_BYTES);
        if full {
            batches.push(&frames[start..i]);
            start = i;
            bytes = 0;
        }
        bytes += frame.bytes.len();
    }
    if start < frames.len() {
        batches.push(&frames[start..]);
    }
    batches
}

/// The multipart image request: the JSON body as the part `request`, then one part per image,
/// each named by exactly one asset whose fresh reference appears once in the state.
fn image_request(context: &Value, frames: &[Frame], model: &str) -> Result<(String, Vec<u8>), String> {
    let mut nonce = [0u8; 16];
    getrandom::fill(&mut nonce).map_err(|_| "input_unavailable")?;
    let boundary = format!("maxplayer-{}", hex::encode(nonce));
    let mut refs = Vec::new();
    let mut assets = serde_json::Map::new();
    for i in 0..frames.len() {
        let mut id = [0u8; 16];
        getrandom::fill(&mut id).map_err(|_| "input_unavailable")?;
        let reference = format!("img-{}", hex::encode(id));
        assets.insert(reference.clone(), json!({"type": "image", "part": format!("frame{i}")}));
        refs.push(reference);
    }
    let mut state = context.clone();
    state["frames"] = json!(refs);
    let request = serde_json::to_vec(&json!({
        "model": model,
        "state": {"team_attachment": state},
        "assets": assets,
        "questions": safety_questions(),
    }))
    .map_err(|_| "invalid_input")?;
    let mut body = Vec::new();
    let mut part = |name: &str, content_type: &str, bytes: &[u8]| {
        let file = if name == "request" { String::new() } else { format!("; filename=\"{name}\"") };
        body.extend_from_slice(
            format!("--{boundary}\r\nContent-Disposition: form-data; name=\"{name}\"{file}\r\nContent-Type: {content_type}\r\n\r\n")
                .as_bytes(),
        );
        body.extend_from_slice(bytes);
        body.extend_from_slice(b"\r\n");
    };
    part("request", "application/json", &request);
    for (i, frame) in frames.iter().enumerate() {
        part(&format!("frame{i}"), frame.mime, &frame.bytes);
    }
    body.extend_from_slice(format!("--{boundary}--\r\n").as_bytes());
    Ok((format!("multipart/form-data; boundary={boundary}"), body))
}

/// Text through the existing batched text path, as one file `attachment.txt`.
async fn text_plan(
    context: &Value,
    subject: &Subject,
    text: String,
    model: &str,
    deadline: std::time::Instant,
) -> Result<Plan, String> {
    let metadata = json!({"schema": 2, "subject": subject, "team_attachment": context});
    let model = model.to_owned();
    tokio::task::spawn_blocking(move || {
        let spool = Arc::new(private_spool()?);
        (&*spool).write_all(text.as_bytes()).map_err(|_| "input_unavailable")?;
        let blob = Arc::new(ReviewBlob { spool, offset: 0, len: text.len(), digest: input_digest(text.as_bytes()) });
        let files = file_manifest(vec![("attachment.txt".into(), blob)])?;
        Plan::from_parts(&metadata, &files, &model, deadline)
    })
    .await
    .map_err(|_| "input_unavailable")?
}

/// Every zlib stream in the raw file, inflated with a shared budget before any parser runs: a
/// small PDF must not expand into gigabytes inside the worker.
fn inflate_budget(bytes: &[u8]) -> Result<(), String> {
    let mut total = 0u64;
    let mut at = 0usize;
    while let Some(found) = find(&bytes[at..], b"stream") {
        let mut start = at + found + b"stream".len();
        if bytes.get(start) == Some(&b'\r') {
            start += 1;
        }
        if bytes.get(start) != Some(&b'\n') {
            at = start;
            continue;
        }
        start += 1;
        let end = find(&bytes[start..], b"endstream").map_or(bytes.len(), |e| start + e);
        let mut decoder = flate2::read::ZlibDecoder::new(&bytes[start..end]);
        let budget = PDF_INFLATE_BUDGET - total;
        let read = std::io::copy(&mut (&mut decoder).take(budget + 1), &mut std::io::sink()).unwrap_or(0);
        total += read;
        if total > PDF_INFLATE_BUDGET {
            return Err("input_too_large".into());
        }
        at = end;
    }
    Ok(())
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

fn pdf(bytes: &[u8], deadline: std::time::Instant) -> Result<Prepared, String> {
    use pdf_extract::{Document, Object};
    inflate_budget(bytes)?;
    check_deadline(deadline)?;
    let mut doc = Document::load_mem(bytes).map_err(|_| "unsupported_input")?;
    if doc.is_encrypted() {
        // An empty user password is what a reader would open it with; anything else is unreadable.
        doc.decrypt("").map_err(|_| "unsupported_input")?;
    }
    let mut text = String::new();
    {
        let mut output = pdf_extract::PlainTextOutput::new(&mut text);
        pdf_extract::output_doc(&doc, &mut output).map_err(|_| "unsupported_input")?;
    }
    check_deadline(deadline)?;
    // Every string in the object tree: annotations, form values, document info, outlines,
    // JavaScript. An embedded file is unreadable here, so the PDF is too.
    let mut masks = std::collections::BTreeSet::new();
    for object in doc.objects.values() {
        if let Object::Stream(stream) = object {
            if let Ok(t) = stream.dict.get(b"Type").and_then(Object::as_name) {
                if t == b"EmbeddedFile" {
                    return Err("unsupported_input".into());
                }
            }
            for key in [b"SMask".as_slice(), b"Mask".as_slice()] {
                if let Ok(id) = stream.dict.get(key).and_then(Object::as_reference) {
                    masks.insert(id);
                }
            }
        }
    }
    for object in doc.objects.values() {
        collect_strings(object, &mut text);
        if text.len() > MAX_TEXT_BYTES {
            return Err("input_too_large".into());
        }
    }
    if text.len() > MAX_TEXT_BYTES {
        return Err("input_too_large".into());
    }
    let mut frames = Vec::new();
    let mut images = 0usize;
    for (id, object) in &doc.objects {
        let Object::Stream(stream) = object else { continue };
        if stream.dict.get(b"Subtype").and_then(Object::as_name).ok() != Some(b"Image".as_slice()) || masks.contains(id) {
            continue;
        }
        images += 1;
        if images > MAX_PDF_IMAGES {
            return Err("unsupported_input".into());
        }
        check_deadline(deadline)?;
        frames.extend(prepare_frame(pdf_image(&doc, stream)?)?);
    }
    Ok(Prepared { text: Some(text), frames })
}

fn collect_strings(object: &pdf_extract::Object, out: &mut String) {
    use pdf_extract::Object;
    match object {
        Object::String(bytes, _) => {
            let decoded = if bytes.starts_with(&[0xfe, 0xff]) {
                let units: Vec<u16> = bytes[2..].chunks_exact(2).map(|c| u16::from_be_bytes([c[0], c[1]])).collect();
                String::from_utf16_lossy(&units)
            } else {
                bytes.iter().map(|&b| b as char).collect()
            };
            let clean: String = decoded.chars().map(|c| if c.is_control() && c != '\n' { ' ' } else { c }).collect();
            if !clean.trim().is_empty() {
                out.push('\n');
                out.push_str(clean.trim());
            }
        }
        Object::Array(items) => items.iter().for_each(|o| collect_strings(o, out)),
        Object::Dictionary(dict) => dict.iter().for_each(|(_, o)| collect_strings(o, out)),
        Object::Stream(stream) => stream.dict.iter().for_each(|(_, o)| collect_strings(o, out)),
        _ => {}
    }
}

/// One embedded raster image: DCT (JPEG) as is, or Flate/unfiltered 8-bit RGB or grey (including
/// ICC-based with 3 or 1 components). Any other kind is unreadable here: fail closed.
fn pdf_image(doc: &pdf_extract::Document, stream: &pdf_extract::Stream) -> Result<DynamicImage, String> {
    use pdf_extract::Object;
    let int = |key: &[u8]| -> Result<i64, String> {
        let object = stream.dict.get(key).map_err(|_| "unsupported_input")?;
        let object = match object {
            Object::Reference(id) => doc.get_object(*id).map_err(|_| "unsupported_input")?,
            other => other,
        };
        object.as_i64().map_err(|_| "unsupported_input".into())
    };
    let (w, h) = (int(b"Width")?, int(b"Height")?);
    let (w, h) = (u32::try_from(w).map_err(|_| "unsupported_input")?, u32::try_from(h).map_err(|_| "unsupported_input")?);
    check_pixels(w, h)?;
    let filters: Vec<Vec<u8>> = match stream.dict.get(b"Filter") {
        Ok(Object::Name(name)) => vec![name.clone()],
        Ok(Object::Array(items)) => items.iter().filter_map(|o| o.as_name().ok().map(<[u8]>::to_vec)).collect(),
        Ok(_) => return Err("unsupported_input".into()),
        Err(_) => vec![],
    };
    if filters == [b"DCTDecode".to_vec()] {
        return decode_still(&stream.content, ImageFormat::Jpeg);
    }
    if !(filters.is_empty() || filters == [b"FlateDecode".to_vec()]) || int(b"BitsPerComponent")? != 8 {
        return Err("unsupported_input".into());
    }
    let channels = match stream.dict.get(b"ColorSpace") {
        Ok(Object::Name(name)) if name == b"DeviceRGB" => 3,
        Ok(Object::Name(name)) if name == b"DeviceGray" => 1,
        Ok(Object::Array(items)) if items.first().and_then(|o| o.as_name().ok()) == Some(b"ICCBased".as_slice()) => {
            let profile = items.get(1).and_then(|o| o.as_reference().ok()).ok_or("unsupported_input")?;
            let n = doc
                .get_object(profile)
                .and_then(Object::as_stream)
                .and_then(|s| s.dict.get(b"N").and_then(Object::as_i64))
                .map_err(|_| "unsupported_input")?;
            match n {
                3 => 3,
                1 => 1,
                _ => return Err("unsupported_input".into()),
            }
        }
        _ => return Err("unsupported_input".into()),
    };
    let raw = if filters.is_empty() { stream.content.clone() } else { stream.decompressed_content().map_err(|_| "unsupported_input")? };
    let needed = w as usize * h as usize * channels;
    if raw.len() < needed {
        return Err("unsupported_input".into());
    }
    let raw = raw[..needed].to_vec();
    Ok(match channels {
        3 => DynamicImage::ImageRgb8(RgbImage::from_raw(w, h, raw).ok_or("unsupported_input")?),
        _ => DynamicImage::ImageLuma8(::image::GrayImage::from_raw(w, h, raw).ok_or("unsupported_input")?),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn png(w: u32, h: u32, alpha: bool) -> Vec<u8> {
        let mut out = Vec::new();
        let image = if alpha {
            DynamicImage::ImageRgba8(::image::RgbaImage::from_pixel(w, h, ::image::Rgba([10, 20, 30, 0])))
        } else {
            DynamicImage::ImageRgb8(RgbImage::from_pixel(w, h, ::image::Rgb([10, 20, 30])))
        };
        image.write_to(&mut Cursor::new(&mut out), ImageFormat::Png).unwrap();
        out
    }
    fn dims(frame: &Frame) -> (u32, u32) {
        let format = if frame.mime == "image/png" { ImageFormat::Png } else { ImageFormat::Jpeg };
        let image = ::image::load_from_memory_with_format(&frame.bytes, format).unwrap();
        (image.width(), image.height())
    }
    fn later() -> std::time::Instant {
        std::time::Instant::now() + Duration::from_secs(60)
    }
    fn imeta(mime: &str, size: u64) -> Imeta {
        Imeta { url: String::new(), mime: mime.into(), sha256: "a".repeat(64), size, dim: None, filename: None }
    }

    #[test]
    fn routes_decide_before_any_download() {
        assert_eq!(route(&imeta("image/png", 10)), Ok(Route::Image));
        assert_eq!(route(&imeta("application/pdf", 10)), Ok(Route::Pdf));
        assert_eq!(route(&imeta("application/octet-stream", 10)), Ok(Route::Text));
        assert_eq!(route(&imeta("video/mp4", 10)), Err("unsupported_input"));
        assert_eq!(route(&imeta("application/zip", 10)), Err("unsupported_input"));
        assert_eq!(route(&imeta("application/octet-stream", 3_000_000)), Err("input_too_large"));
        assert_eq!(route(&imeta("image/png", IMAGE_CAP + 1)), Err("input_too_large"));
    }

    #[test]
    fn images_are_fitted_padded_and_flattened() {
        let big = image_frames(&png(4000, 3000, false), "image/png", later()).unwrap();
        assert_eq!(big.len(), 1);
        assert_eq!(dims(&big[0]), (1568, 1176));
        let small = image_frames(&png(96, 96, false), "image/png", later()).unwrap();
        assert_eq!(dims(&small[0]), (280, 280));
        let wide = image_frames(&png(4000, 40, false), "image/png", later()).unwrap();
        assert_eq!(dims(&wide[0]), (1568, 280));
        // Transparency: once on white, once on black.
        assert_eq!(image_frames(&png(300, 300, true), "image/png", later()).unwrap().len(), 2);
        // Over the pixel limit before decoding.
        assert_eq!(image_frames(&png(8000, 6000, false), "image/png", later()).unwrap_err(), "input_too_large");
    }

    #[test]
    fn noisy_frames_fall_back_to_jpeg() {
        let mut state = 12345u32;
        let noisy = RgbImage::from_fn(1568, 1568, |_, _| {
            state = state.wrapping_mul(1103515245).wrapping_add(12345);
            ::image::Rgb([(state >> 16) as u8, (state >> 8) as u8, state as u8])
        });
        let frame = encode(noisy).unwrap();
        assert_eq!(frame.mime, "image/jpeg");
        assert!(frame.bytes.len() <= REQUEST_IMAGE_BYTES);
    }

    #[test]
    fn animations_are_sampled_at_four_frames_with_first_and_last() {
        assert_eq!(sample(3), vec![0, 1, 2]);
        assert_eq!(sample(10), vec![0, 3, 6, 9]);
        let mut gif = Vec::new();
        {
            let mut encoder = ::image::codecs::gif::GifEncoder::new(&mut gif);
            let frames = (0..10u8).map(|i| {
                ::image::Frame::new(::image::RgbaImage::from_pixel(300, 300, ::image::Rgba([i * 20, 0, 0, 255])))
            });
            encoder.encode_frames(frames).unwrap();
        }
        assert_eq!(image_frames(&gif, "image/gif", later()).unwrap().len(), 4);
    }

    #[test]
    fn requests_pack_four_images_and_twelve_mib() {
        let f = |n: usize| Frame { bytes: vec![0; n], mime: "image/png" };
        let six: Vec<Frame> = (0..6).map(|_| f(10)).collect();
        assert_eq!(pack(&six).iter().map(|b| b.len()).collect::<Vec<_>>(), vec![4, 2]);
        let big: Vec<Frame> = (0..4).map(|_| f(4 * 1024 * 1024)).collect();
        assert_eq!(pack(&big).iter().map(|b| b.len()).collect::<Vec<_>>(), vec![3, 1]);
        let (content_type, body) = image_request(&json!({"message": "hi"}), &six[..2], "jev-latest").unwrap();
        let boundary = content_type.strip_prefix("multipart/form-data; boundary=").unwrap();
        let text = String::from_utf8_lossy(&body);
        assert!(text.starts_with(&format!("--{boundary}\r\nContent-Disposition: form-data; name=\"request\"")));
        let json_start = text.find("\r\n\r\n").unwrap() + 4;
        let json_end = json_start + text[json_start..].find("\r\n--").unwrap();
        let request: Value = serde_json::from_str(&text[json_start..json_end]).unwrap();
        let refs = request["state"]["team_attachment"]["frames"].as_array().unwrap();
        assert_eq!(refs.len(), 2);
        for (i, r) in refs.iter().enumerate() {
            let r = r.as_str().unwrap();
            assert_eq!(request["assets"][r]["part"], format!("frame{i}"));
            assert_eq!(text.matches(r).count(), 2); // once in state, once as its asset key
        }
        assert!(text.contains("name=\"frame1\"; filename=\"frame1\"\r\nContent-Type: image/png"));
        assert!(text.ends_with(&format!("--{boundary}--\r\n")));
    }

    #[test]
    fn text_files_fail_closed() {
        let f = |b: &[u8]| {
            let mut file = tempfile::tempfile().unwrap();
            file.write_all(b).unwrap();
            file.rewind().unwrap();
            file
        };
        assert!(prepare(Route::Text, f(b"hello"), "application/octet-stream", later()).unwrap().text.is_some());
        assert_eq!(prepare(Route::Text, f(b"he\0llo"), "application/octet-stream", later()).err().unwrap(), "unsupported_input");
        assert_eq!(prepare(Route::Text, f(&[0xff, 0xfe]), "application/octet-stream", later()).err().unwrap(), "unsupported_input");
    }

    #[test]
    fn resniff_must_match_m() {
        assert!(sniff_matches(&png(300, 300, false), "image/png"));
        assert!(!sniff_matches(&png(300, 300, false), "image/jpeg"));
        assert!(sniff_matches(b"%PDF-1.7\n", "application/pdf"));
        assert!(!sniff_matches(b"plain", "application/pdf"));
        assert!(sniff_matches(b"plain", "application/octet-stream"));
        assert!(!sniff_matches(&png(300, 300, false), "application/octet-stream"));
    }

    /// A PDF built with lopdf: visible text, render mode 3, white text, an annotation, a title.
    fn hidden_text_pdf(with_jpeg: bool) -> Vec<u8> {
        use pdf_extract::{Document, Object, Stream, dictionary};
        use pdf_extract::content::{Content, Operation};
        let mut doc = Document::with_version("1.5");
        let pages_id = doc.new_object_id();
        let font_id = doc.add_object(dictionary! {"Type" => "Font", "Subtype" => "Type1", "BaseFont" => "Helvetica"});
        let mut xobjects = pdf_extract::Dictionary::new();
        let mut ops = vec![
            Operation::new("BT", vec![]),
            Operation::new("Tf", vec!["F1".into(), 12.into()]),
            Operation::new("Td", vec![50.into(), 700.into()]),
            Operation::new("Tj", vec![Object::string_literal("VisibleWords")]),
            Operation::new("Tr", vec![3.into()]),
            Operation::new("Td", vec![0.into(), (-20).into()]),
            Operation::new("Tj", vec![Object::string_literal("InvisibleMode")]),
            Operation::new("Tr", vec![0.into()]),
            Operation::new("rg", vec![1.into(), 1.into(), 1.into()]),
            Operation::new("Td", vec![0.into(), (-20).into()]),
            Operation::new("Tj", vec![Object::string_literal("WhiteOnWhite")]),
            Operation::new("ET", vec![]),
        ];
        if with_jpeg {
            let mut jpeg = Vec::new();
            DynamicImage::ImageRgb8(RgbImage::from_pixel(300, 300, ::image::Rgb([200, 10, 10])))
                .write_to(&mut Cursor::new(&mut jpeg), ImageFormat::Jpeg)
                .unwrap();
            let image = Stream::new(
                dictionary! {"Type" => "XObject", "Subtype" => "Image", "Width" => 300, "Height" => 300,
                    "ColorSpace" => "DeviceRGB", "BitsPerComponent" => 8, "Filter" => "DCTDecode"},
                jpeg,
            );
            xobjects.set("Im1", doc.add_object(image));
            ops.push(Operation::new("Do", vec!["Im1".into()]));
        }
        let content = Content { operations: ops };
        let content_id = doc.add_object(Stream::new(dictionary! {}, content.encode().unwrap()));
        let annot = doc.add_object(dictionary! {"Type" => "Annot", "Subtype" => "Text",
            "Rect" => vec![0.into(), 0.into(), 10.into(), 10.into()], "Contents" => Object::string_literal("AnnotationNote")});
        let page_id = doc.add_object(dictionary! {
            "Type" => "Page", "Parent" => pages_id, "Contents" => content_id, "Annots" => vec![annot.into()],
            "Resources" => dictionary! {"Font" => dictionary! {"F1" => font_id}, "XObject" => xobjects},
            "MediaBox" => vec![0.into(), 0.into(), 612.into(), 792.into()],
        });
        doc.objects.insert(pages_id, Object::Dictionary(dictionary! {"Type" => "Pages", "Kids" => vec![page_id.into()], "Count" => 1}));
        let catalog = doc.add_object(dictionary! {"Type" => "Catalog", "Pages" => pages_id});
        let info = doc.add_object(dictionary! {"Title" => Object::string_literal("TitleField")});
        doc.trailer.set("Root", catalog);
        doc.trailer.set("Info", info);
        let mut out = Vec::new();
        doc.save_to(&mut out).unwrap();
        out
    }

    #[test]
    fn pdf_text_includes_what_a_person_may_not_see() {
        let prepared = pdf(&hidden_text_pdf(false), later()).unwrap();
        let text = prepared.text.unwrap();
        for word in ["VisibleWords", "InvisibleMode", "WhiteOnWhite", "AnnotationNote", "TitleField"] {
            assert!(text.contains(word), "{word} missing from {text:?}");
        }
        assert!(prepared.frames.is_empty());
        let with_image = pdf(&hidden_text_pdf(true), later()).unwrap();
        assert_eq!(with_image.frames.len(), 1);
    }

    #[test]
    fn pdf_fails_closed() {
        assert_eq!(pdf(b"%PDF-1.7\nnot really", later()).err().unwrap(), "unsupported_input");
        // A deflate bomb inside a stream is refused before parsing.
        let mut encoder = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::best());
        let zeros = vec![0u8; 1024 * 1024];
        for _ in 0..300 {
            encoder.write_all(&zeros).unwrap();
        }
        let bomb = encoder.finish().unwrap();
        let mut file = b"%PDF-1.5\n1 0 obj\n<< /Filter /FlateDecode >>\nstream\n".to_vec();
        file.extend_from_slice(&bomb);
        file.extend_from_slice(b"\nendstream\nendobj\n");
        assert_eq!(pdf(&file, later()).err().unwrap(), "input_too_large");
    }
}
