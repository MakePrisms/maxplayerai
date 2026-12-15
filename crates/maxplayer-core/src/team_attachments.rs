//! Team attachments (`docs/specs/team-attachment-send-fetch.md`), the parts shared by the
//! `maxplayer team` client and the content-service reviewer:
//! - the classifier that mirrors the relay's upload rules (§2.2);
//! - the `imeta` rules a reader applies before showing, screening or fetching (§3);
//! - the strict Blossom (kind 24242) authorization the relay requires (§2.4, §4.5).
use nostr_sdk::prelude::*;
use serde::{Deserialize, Serialize};

/// Files per message (§2.1) and attachments per fetch (§4.1).
pub const MAX_PER_MESSAGE: usize = 4;
/// Largest total one fetch downloads, and the largest default upload cap (§4.1).
pub const MAX_FETCH_BYTES: u64 = 500 * 1024 * 1024;
/// Leading bytes the classifier reads. The relay sniffs 4 KiB to route video and the whole body
/// otherwise; `infer` matchers look at prefixes, and 64 KiB covers the zip-based office matchers.
pub const SNIFF_BYTES: usize = 64 * 1024;
/// Blossom auth lifetime: the relay's strict mode allows at most 60 s (`buzz-media/src/auth.rs`).
pub const AUTH_LIFETIME_SECS: u64 = 55;
/// Longest `filename` the relay accepts, in bytes (`handlers/imeta.rs`).
pub const MAX_FILENAME_BYTES: usize = 255;

// Copied from the relay (`crates/buzz/crates/buzz-media/src/validation.rs`). The relay still
// decides; a drift costs a stranded upload or a refusal the relay would not have made (§10).
const MP4_BRANDS: &[[u8; 4]] = &[
    *b"isom", *b"iso2", *b"iso3", *b"iso4", *b"iso5", *b"iso6", *b"iso7", *b"iso8", *b"iso9",
    *b"mp41", *b"mp42", *b"avc1", *b"dash", *b"M4V ",
];
const BLOCKED_FILE_MIME_TYPES: &[&str] = &[
    "application/xhtml+xml",
    "image/svg+xml",
    "application/javascript",
    "text/javascript",
    "application/x-msdownload",
    "application/x-executable",
    "application/vnd.microsoft.portable-executable",
    "application/x-mach-binary",
    "application/x-sharedlib",
    "application/x-elf",
    "application/x-msi",
    "application/vnd.android.package-archive",
    "application/x-apple-diskimage",
];
const IMAGE_MIMES: &[&str] = &["image/jpeg", "image/png", "image/gif", "image/webp"];

/// An attachment type, as the team setting names it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Class {
    Image,
    Video,
    Audio,
    File,
}
impl Class {
    pub fn as_str(self) -> &'static str {
        match self {
            Class::Image => "image",
            Class::Video => "video",
            Class::Audio => "audio",
            Class::File => "file",
        }
    }
    /// The relay's rule (`buzz_core::channel::attachment_type_for_mime`): the MIME's top level.
    pub fn of_mime(mime: &str) -> Class {
        let top = mime.split('/').next().unwrap_or_default().trim();
        if top.eq_ignore_ascii_case("image") {
            Class::Image
        } else if top.eq_ignore_ascii_case("video") {
            Class::Video
        } else if top.eq_ignore_ascii_case("audio") {
            Class::Audio
        } else {
            Class::File
        }
    }
    /// The relay's default upload cap for this type and MIME (§2.2).
    pub fn cap(self, mime: &str) -> u64 {
        match self {
            Class::Image if mime == "image/gif" => 10 * 1024 * 1024,
            Class::Image => 50 * 1024 * 1024,
            Class::Video => 500 * 1024 * 1024,
            Class::Audio => 0,
            Class::File => 100 * 1024 * 1024,
        }
    }
}

/// What the relay would make of a file, from its leading bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Sniff {
    Accepted { class: Class, mime: String },
    /// The relay refuses this kind of file; the MIME is what it was recognised as.
    Refused(String),
}

fn ftyp_payload(bytes: &[u8]) -> Option<&[u8]> {
    if bytes.len() < 16 || &bytes[4..8] != b"ftyp" {
        return None;
    }
    let compact = u32::from_be_bytes(bytes[..4].try_into().ok()?) as u64;
    let (declared, header) = match compact {
        1 => {
            if bytes.len() < 24 {
                return None;
            }
            (u64::from_be_bytes(bytes[8..16].try_into().ok()?), 16usize)
        }
        0 => (bytes.len() as u64, 8usize),
        n => (n, 8usize),
    };
    if declared < (header + 8) as u64 {
        return None;
    }
    let end = usize::try_from(declared).unwrap_or(usize::MAX).min(bytes.len());
    (end >= header + 8).then(|| &bytes[header..end])
}

fn is_mp4(bytes: &[u8]) -> bool {
    let Some(payload) = ftyp_payload(bytes) else {
        return false;
    };
    let brand = |b: &[u8]| <[u8; 4]>::try_from(b).is_ok_and(|b| MP4_BRANDS.contains(&b));
    brand(&payload[..4]) || payload[8..].chunks_exact(4).any(brand)
}

/// Classify a file from its leading bytes the way the relay's upload path does (§2.2).
pub fn classify(head: &[u8]) -> Sniff {
    let sniffed = infer::get(head).map(|k| k.mime_type().to_string());
    // The relay routes every ISO-BMFF (and anything `infer` calls mp4) to its video pipeline,
    // which takes only the mp4 brands.
    if sniffed.as_deref() == Some("video/mp4") || ftyp_payload(head).is_some() {
        return if is_mp4(head) {
            Sniff::Accepted { class: Class::Video, mime: "video/mp4".into() }
        } else {
            Sniff::Refused(sniffed.unwrap_or_else(|| "application/iso-bmff".into()))
        };
    }
    match sniffed {
        Some(mime) if IMAGE_MIMES.contains(&mime.as_str()) => Sniff::Accepted { class: Class::Image, mime },
        Some(mime) if mime.starts_with("audio/") => Sniff::Accepted { class: Class::Audio, mime },
        Some(mime) if mime.starts_with("image/") || mime.starts_with("video/") => Sniff::Refused(mime),
        Some(mime) if BLOCKED_FILE_MIME_TYPES.contains(&mime.as_str()) => Sniff::Refused(mime),
        Some(mime) => Sniff::Accepted { class: Class::File, mime },
        None => Sniff::Accepted { class: Class::File, mime: "application/octet-stream".into() },
    }
}

/// The file extension a fetched attachment is saved with: from the sniffed MIME, never from the
/// sender's file name (§4.6).
pub fn extension(mime: &str) -> &'static str {
    match mime {
        "image/png" => "png",
        "image/jpeg" => "jpg",
        "image/gif" => "gif",
        "image/webp" => "webp",
        "video/mp4" => "mp4",
        "application/pdf" => "pdf",
        _ => "bin",
    }
}

/// A sender file name made safe for `imeta`: separators and control characters become `_`, cut
/// at a character boundary to [`MAX_FILENAME_BYTES`], `file` when nothing is left (§2.6).
pub fn sanitize_filename(name: &str) -> String {
    let mut out = String::new();
    for c in name.chars() {
        let c = if c == '/' || c == '\\' || c.is_control() { '_' } else { c };
        if out.len() + c.len_utf8() > MAX_FILENAME_BYTES {
            break;
        }
        out.push(c);
    }
    if out.trim().is_empty() { "file".into() } else { out }
}

/// One attachment of a message, after the §3 rules.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Imeta {
    pub url: String,
    pub mime: String,
    pub sha256: String,
    pub size: u64,
    pub dim: Option<String>,
    pub filename: Option<String>,
}
impl Imeta {
    pub fn class(&self) -> Class {
        Class::of_mime(&self.mime)
    }
}

fn hex64(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// The relay's host (`relay.example` or `relay.example:8443`) for a `wss://`/`ws://` relay URL.
pub fn relay_host(relay: &str) -> Option<String> {
    let url = Url::parse(relay).ok()?;
    let host = url.host_str()?.to_ascii_lowercase();
    Some(match url.port() {
        Some(port) => format!("{host}:{port}"),
        None => host,
    })
}

/// The HTTPS origin media lives on for a relay URL (`wss://h` -> `https://h`, `ws://h` -> `http://h`).
pub fn media_origin(relay: &str) -> Option<String> {
    let url = Url::parse(relay).ok()?;
    let scheme = match url.scheme() {
        "wss" => "https",
        "ws" => "http",
        _ => return None,
    };
    Some(format!("{scheme}://{}", relay_host(relay)?))
}

/// The §2.5 URL rule: `/media/<sha256>.<ext>` or the relay's own `<origin>/media/<sha256>.<ext>`,
/// `ext` 1–8 lowercase letters or digits, and no `?`, `#` or `%`.
pub fn is_local_media_url(url: &str, relay: &str, sha256: &str) -> bool {
    media_path(url, Some(relay), sha256)
}

/// The URL rule with the origin left open when `relay` is `None`: what a party without the
/// reader's relay (the review request's own check) can verify. The reviewer re-checks against
/// its configured relay before it downloads anything.
fn media_path(url: &str, relay: Option<&str>, sha256: &str) -> bool {
    let rest = match url.strip_prefix("/media/") {
        Some(rest) => rest,
        None => {
            let after = match relay {
                Some(relay) => {
                    let Some(origin) = media_origin(relay) else { return false };
                    let Some(after) = url.strip_prefix(origin.as_str()) else { return false };
                    after
                }
                None => {
                    // `http://` too: a `ws://` relay serves media over plain HTTP (tests, local
                    // relays). The reviewer still checks the URL against its own relay.
                    let Some(rest) = url.strip_prefix("https://").or_else(|| url.strip_prefix("http://")) else { return false };
                    let Some(slash) = rest.find('/') else { return false };
                    let authority = &rest[..slash];
                    if authority.is_empty() || authority.contains(['@', '?', '#', '%']) {
                        return false;
                    }
                    &rest[slash..]
                }
            };
            let Some(rest) = after.strip_prefix("/media/") else { return false };
            rest
        }
    };
    if rest.contains(['?', '#', '%', '/']) {
        return false;
    }
    let Some((hash, ext)) = rest.split_once('.') else { return false };
    hash == sha256
        && (1..=8).contains(&ext.len())
        && ext.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
}

/// The §2.5 thumbnail rule: `thumb` is kept only when it is this relay's
/// `/media/<sha256>.thumb.<ext>` (relative, or under the relay's media origin) of the same blob.
pub fn is_local_thumb_url(thumb: &str, relay: &str, sha256: &str) -> bool {
    let path = match thumb.strip_prefix("/media/") {
        Some(rest) => Some(rest),
        None => media_origin(relay).and_then(|origin| thumb.strip_prefix(origin.as_str())?.strip_prefix("/media/")),
    };
    let Some(ext) = path.and_then(|p| p.strip_prefix(sha256)).and_then(|p| p.strip_prefix(".thumb.")) else {
        return false;
    };
    hex64(sha256) && (1..=8).contains(&ext.len()) && ext.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
}

/// Every `imeta` of `event` in tag order: `Ok` when it passes the §3 rules against `relay`, `Err`
/// (shown as `[attachment, invalid]`, never fetched) otherwise.
pub fn imetas(event: &Event, relay: &str) -> Vec<Result<Imeta, ()>> {
    imetas_on(event, Some(relay))
}

/// [`imetas`] with the URL origin left open (see [`media_path`]).
pub fn imetas_any_origin(event: &Event) -> Vec<Result<Imeta, ()>> {
    imetas_on(event, None)
}

/// Whether `event` carries any `imeta` tag at all, valid or not.
pub fn has_imeta(event: &Event) -> bool {
    event.tags.iter().any(|t| t.as_slice().first().map(String::as_str) == Some("imeta"))
}

/// Whether any `imeta` tag of `event`, valid or not, has an `x` field equal to `sha256`.
pub fn imeta_names(event: &Event, sha256: &str) -> bool {
    let field = format!("x {sha256}");
    event.tags.iter().any(|t| {
        let s = t.as_slice();
        s.first().map(String::as_str) == Some("imeta") && s[1..].iter().any(|f| *f == field)
    })
}

fn imetas_on(event: &Event, relay: Option<&str>) -> Vec<Result<Imeta, ()>> {
    event
        .tags
        .iter()
        .filter(|t| t.as_slice().first().map(String::as_str) == Some("imeta"))
        .map(|t| parse_imeta(&t.as_slice()[1..], relay))
        .collect()
}

fn parse_imeta(fields: &[String], relay: Option<&str>) -> Result<Imeta, ()> {
    let (mut url, mut m, mut x, mut size) = (vec![], vec![], vec![], vec![]);
    let (mut dim, mut filename) = (None, None);
    for field in fields {
        let Some((key, value)) = field.split_once(' ') else { continue };
        match key {
            "url" => url.push(value),
            "m" => m.push(value),
            "x" => x.push(value),
            "size" => size.push(value),
            "dim" => dim = Some(value.to_string()),
            "filename" => filename = Some(value.to_string()),
            _ => {}
        }
    }
    let ([url], [m], [x], [size]) = (url.as_slice(), m.as_slice(), x.as_slice(), size.as_slice()) else {
        return Err(());
    };
    let size: u64 = size.parse().map_err(|_| ())?;
    if !hex64(x) || m.is_empty() || !media_path(url, relay, x) {
        return Err(());
    }
    Ok(Imeta {
        url: url.to_string(),
        mime: m.to_string(),
        sha256: x.to_string(),
        size,
        dim,
        filename,
    })
}

/// The `imeta` tag a sender publishes for one uploaded file (§2.6), fields in the relay's order.
pub fn imeta_tag(fields: &[(&str, String)]) -> Result<Tag, String> {
    let mut parts = vec!["imeta".to_string()];
    parts.extend(fields.iter().map(|(k, v)| format!("{k} {v}")));
    Tag::parse(parts).map_err(|e| format!("imeta tag: {e}"))
}

/// What a Blossom request is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verb {
    Upload,
    Get,
}

/// `Authorization: Nostr <base64>` for one Blossom request under the relay's strict rules: a
/// kind 24242 with content `Upload <sha256>` or `Get <sha256>`, exactly one each of `t`, `x` and
/// `server` (the relay host), and `expiration` = `created_at` + 55 s. Sign it just before use.
pub fn blossom_auth(keys: &Keys, verb: Verb, sha256: &str, relay: &str) -> Result<String, String> {
    use base64::Engine as _;
    let event = blossom_event(keys, verb, sha256, relay, Timestamp::now())?;
    Ok(format!("Nostr {}", base64::engine::general_purpose::STANDARD.encode(event.as_json())))
}

/// The signed kind 24242 of [`blossom_auth`] for a given `created_at`: fixed inputs give a fixed
/// event id, which the browser chat's vectors pin (`testdata/web-rules/attachments.json`).
pub fn blossom_event(keys: &Keys, verb: Verb, sha256: &str, relay: &str, now: Timestamp) -> Result<Event, String> {
    if !hex64(sha256) {
        return Err("blossom: invalid sha256".into());
    }
    let host = relay_host(relay).ok_or("blossom: invalid relay url")?;
    let (t, content) = match verb {
        Verb::Upload => ("upload", format!("Upload {sha256}")),
        Verb::Get => ("get", format!("Get {sha256}")),
    };
    let expiration = Timestamp::from(now.as_secs() + AUTH_LIFETIME_SECS);
    let tag = |v: [&str; 2]| Tag::parse(v).map_err(|e| format!("blossom: {e}"));
    EventBuilder::new(Kind::Custom(24242), content)
        .custom_created_at(now)
        .tags([
            tag(["t", t])?,
            tag(["x", sha256])?,
            tag(["server", &host])?,
            tag(["expiration", &expiration.as_secs().to_string()])?,
        ])
        .sign_with_keys(keys)
        .map_err(|e| format!("blossom: sign: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    const RELAY: &str = "wss://relay.example";
    const X: &str = "3700349e2b1b4d8e1c2a4b5c6d7e8f90a1b2c3d4e5f60718293a4b5c6d7e8f90";

    fn png() -> Vec<u8> {
        let mut b = vec![0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a, 0, 0, 0, 13, b'I', b'H', b'D', b'R'];
        b.resize(64, 0);
        b
    }
    fn ftyp(major: &[u8; 4], compatible: &[&[u8; 4]]) -> Vec<u8> {
        let mut payload = major.to_vec();
        payload.extend_from_slice(&[0, 0, 0, 0]);
        for c in compatible {
            payload.extend_from_slice(*c);
        }
        let mut b = ((payload.len() + 8) as u32).to_be_bytes().to_vec();
        b.extend_from_slice(b"ftyp");
        b.extend_from_slice(&payload);
        b.resize(b.len() + 32, 0);
        b
    }
    fn accepted(class: Class, mime: &str) -> Sniff {
        Sniff::Accepted { class, mime: mime.into() }
    }

    #[test]
    fn classifier_follows_the_relay() {
        assert_eq!(classify(&png()), accepted(Class::Image, "image/png"));
        assert_eq!(classify(&[0xff, 0xd8, 0xff, 0xe0, 0, 0x10, b'J', b'F', b'I', b'F', 0]), accepted(Class::Image, "image/jpeg"));
        assert_eq!(classify(b"GIF89a\x01\x00\x01\x00"), accepted(Class::Image, "image/gif"));
        assert_eq!(classify(b"RIFF\x24\x00\x00\x00WEBPVP8 "), accepted(Class::Image, "image/webp"));
        assert_eq!(classify(&ftyp(b"isom", &[])), accepted(Class::Video, "video/mp4"));
        // A known compatible brand under an unknown major brand is mp4, as on the relay.
        assert_eq!(classify(&ftyp(b"zzzz", &[b"mp42"])), accepted(Class::Video, "video/mp4"));
        // mov, heic and other ISO-BMFF are refused.
        for major in [b"qt  ", b"heic", b"avif"] {
            assert!(matches!(classify(&ftyp(major, &[])), Sniff::Refused(_)), "{major:?}");
        }
        assert!(matches!(classify(b"\x1aE\xdf\xa3\x93B\x82\x88webm"), Sniff::Refused(_)));
        assert!(matches!(classify(b"BM\x36\x00\x00\x00\x00\x00\x00\x00\x36\x00\x00\x00"), Sniff::Refused(_)));
        let mut elf = b"\x7fELF\x02\x01\x01".to_vec();
        elf.resize(64, 0); // `infer` needs a full ELF header
        assert!(matches!(classify(&elf), Sniff::Refused(m) if m.contains("executable") || m.contains("elf")));
        assert_eq!(classify(b"ID3\x03\x00\x00\x00\x00\x00\x00"), accepted(Class::Audio, "audio/mpeg"));
        assert_eq!(classify(b"%PDF-1.7\n"), accepted(Class::File, "application/pdf"));
        assert_eq!(classify(b"hello, plain text"), accepted(Class::File, "application/octet-stream"));
        assert_eq!(Class::Image.cap("image/gif"), 10 * 1024 * 1024);
    }

    #[test]
    fn filenames_are_sanitized_at_a_character_boundary() {
        assert_eq!(sanitize_filename("a/b\\c\u{7}.png"), "a_b_c_.png");
        assert_eq!(sanitize_filename(""), "file");
        let long = "é".repeat(150); // 300 bytes
        let cut = sanitize_filename(&long);
        assert!(cut.len() <= MAX_FILENAME_BYTES && cut.len() % 2 == 0, "{}", cut.len());
    }

    #[test]
    fn imeta_rules() {
        let sign = |tags: Vec<Vec<String>>| {
            EventBuilder::new(Kind::Custom(9), "hi")
                .tags(tags.into_iter().map(|t| Tag::parse(t).unwrap()))
                .sign_with_keys(&Keys::generate())
                .unwrap()
        };
        let tag = |fields: &[&str]| {
            let mut t = vec!["imeta".to_string()];
            t.extend(fields.iter().map(|s| s.to_string()));
            t
        };
        let url = format!("url https://relay.example/media/{X}.png");
        let ok = tag(&[&url, "m image/png", &format!("x {X}"), "size 12", "filename a.png"]);
        let event = sign(vec![
            ok.clone(),
            tag(&[&format!("url /media/{X}.png"), "m image/png", &format!("x {X}"), "size 12"]),
            tag(&[&format!("url https://evil.example/media/{X}.png"), "m image/png", &format!("x {X}"), "size 12"]),
            tag(&[&format!("url /media/{X}.png?a"), "m image/png", &format!("x {X}"), "size 12"]),
            tag(&[&format!("url /media/{X}.png"), "m image/png", &format!("x {X}"), "size 12", "size 13"]),
            tag(&[&format!("url /media/{X}.png"), "m image/png", &format!("x {}", X.to_uppercase()), "size 12"]),
            tag(&[&url, "m image/png", "size 12"]),
        ]);
        let parsed = imetas(&event, RELAY);
        assert_eq!(parsed.len(), 7);
        let first = parsed[0].clone().unwrap();
        assert_eq!((first.size, first.filename.as_deref(), first.class()), (12, Some("a.png"), Class::Image));
        assert!(parsed[1].is_ok());
        assert!(parsed[2..].iter().all(Result::is_err));
    }

    #[test]
    fn blossom_auth_is_strict() {
        use base64::Engine as _;
        let keys = Keys::generate();
        let header = blossom_auth(&keys, Verb::Get, X, "wss://relay.example").unwrap();
        let json = base64::engine::general_purpose::STANDARD
            .decode(header.strip_prefix("Nostr ").unwrap())
            .unwrap();
        let event = Event::from_json(json).unwrap();
        event.verify().unwrap();
        assert_eq!(event.kind, Kind::Custom(24242));
        assert_eq!(event.content, format!("Get {X}"));
        let count = |k: &str| event.tags.iter().filter(|t| t.as_slice()[0] == k).count();
        assert_eq!((count("t"), count("x"), count("server"), count("expiration")), (1, 1, 1, 1));
        let get = |k: &str| event.tags.iter().find(|t| t.as_slice()[0] == k).unwrap().as_slice()[1].clone();
        assert_eq!(get("server"), "relay.example");
        let exp: u64 = get("expiration").parse().unwrap();
        assert!(exp > event.created_at.as_secs() && exp - event.created_at.as_secs() <= 60);
    }
}
