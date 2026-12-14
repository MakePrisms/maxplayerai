//! Team attachments over the relay's Blossom endpoints (`docs/specs/team-attachment-send-fetch.md`
//! §2 and §4): local checks on a file before it is sent, a streaming `PUT /upload` and the check of
//! the descriptor the relay returns, and a streaming, verified `GET /media/<x>.<ext>` placed safely
//! on disk. Every request carries a fresh strict kind 24242 ([`ta::blossom_auth`]); no redirect is
//! followed.
use maxplayer_core::team_attachments::{self as ta, Class, Imeta, Sniff};
use nostr_sdk::prelude::Keys;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::time::Duration;

type Result<T> = std::result::Result<T, String>;

/// One file to send, after the §2.2 checks. The open descriptor is the one hashed and uploaded,
/// so a path swapped after the check changes nothing that is sent.
#[derive(Debug)]
pub struct Local {
    pub file: File,
    pub filename: String,
    pub sha256: String,
    pub size: u64,
    pub class: Class,
    pub mime: String,
}

/// The §2.2 checks: a regular file (no symlink followed), a kind the relay accepts, under its cap;
/// hashed while read.
pub fn inspect(path: &Path) -> Result<Local> {
    let shown = maxplayer_display(path);
    let mut file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .map_err(|e| match e.raw_os_error() {
            Some(libc::ELOOP) => format!("{shown}: is a symlink; attach the file itself"),
            _ => format!("{shown}: {e}"),
        })?;
    let meta = file.metadata().map_err(|e| format!("{shown}: {e}"))?;
    if !meta.file_type().is_file() {
        return Err(format!("{shown}: not a regular file"));
    }
    let mut head = Vec::with_capacity(ta::SNIFF_BYTES);
    (&mut file).take(ta::SNIFF_BYTES as u64).read_to_end(&mut head).map_err(|e| format!("{shown}: {e}"))?;
    let (class, mime) = match ta::classify(&head) {
        Sniff::Accepted { class, mime } => (class, mime),
        Sniff::Refused(mime) => {
            return Err(format!("{shown}: this kind of file is not accepted by the relay ({mime})"));
        }
    };
    let cap = class.cap(&mime);
    if class != Class::Audio && meta.len() > cap {
        return Err(format!("{shown}: {} is over the relay's {} limit for {} files", human_size(meta.len()), human_size(cap), class.as_str()));
    }
    file.rewind().map_err(|e| format!("{shown}: {e}"))?;
    let (sha256, size) = hash(&mut file).map_err(|e| format!("{shown}: {e}"))?;
    file.rewind().map_err(|e| format!("{shown}: {e}"))?;
    let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    Ok(Local { file, filename: ta::sanitize_filename(&name), sha256, size, class, mime })
}

fn maxplayer_display(path: &Path) -> String {
    crate::display_text(&path.to_string_lossy())
}

fn hash(file: &mut File) -> std::io::Result<(String, u64)> {
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 256 * 1024];
    let mut size = 0u64;
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        size += n as u64;
    }
    Ok((hex::encode(hasher.finalize()), size))
}

/// Sizes as people read them: `12 KB`, `3.4 MB` (1024-based, so the relay's 50 MiB cap reads
/// `50.0 MB`).
pub fn human_size(bytes: u64) -> String {
    const K: u64 = 1024;
    match bytes {
        b if b < K => format!("{b} B"),
        b if b < K * K => format!("{} KB", b.div_ceil(K)),
        b if b < K * K * K => format!("{:.1} MB", b as f64 / (K * K) as f64),
        b => format!("{:.1} GB", b as f64 / (K * K * K) as f64),
    }
}

/// The Blossom descriptor `PUT /upload` returns.
#[derive(Debug, Clone, Deserialize)]
pub struct Descriptor {
    pub url: String,
    pub sha256: String,
    pub size: u64,
    #[serde(rename = "type")]
    pub mime: String,
    #[serde(default)]
    pub dim: Option<String>,
    #[serde(default)]
    pub blurhash: Option<String>,
    #[serde(default)]
    pub thumb: Option<String>,
    #[serde(default)]
    pub duration: Option<f64>,
}

pub fn http_client(timeout: Option<Duration>) -> Result<reqwest::Client> {
    let mut builder = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(10));
    if let Some(t) = timeout {
        builder = builder.timeout(t);
    }
    builder.build().map_err(|e| format!("http client: {e}"))
}

/// The relay's error text (`{"error": …}`), or the status alone.
async fn refusal(response: reqwest::Response) -> String {
    let status = response.status();
    let body = response.bytes().await.unwrap_or_default();
    let text = serde_json::from_slice::<serde_json::Value>(&body)
        .ok()
        .and_then(|v| v.get("error").and_then(|e| e.as_str()).map(str::to_owned))
        .unwrap_or_else(|| String::from_utf8_lossy(&body[..body.len().min(300)]).into_owned());
    let text = crate::display_text(text.trim());
    if text.is_empty() { format!("HTTP {}", status.as_u16()) } else { format!("HTTP {}: {text}", status.as_u16()) }
}

/// §2.4: one `PUT /upload`, the bytes streamed from the descriptor [`inspect`] hashed.
pub async fn upload(client: &reqwest::Client, origin: &str, keys: &Keys, relay: &str, local: &Local) -> Result<Descriptor> {
    let mut file = local.file.try_clone().map_err(|e| format!("{}: {e}", local.filename))?;
    file.rewind().map_err(|e| format!("{}: {e}", local.filename))?;
    let auth = ta::blossom_auth(keys, ta::Verb::Upload, &local.sha256, relay)?;
    let response = client
        .put(format!("{origin}/upload"))
        .header("authorization", auth)
        .header("x-sha-256", &local.sha256)
        .header("content-type", &local.mime)
        .header("content-length", local.size)
        .body(reqwest::Body::from(tokio::fs::File::from_std(file)))
        .send()
        .await
        .map_err(|e| format!("upload of {}: {e}", crate::display_text(&local.filename)))?;
    if !response.status().is_success() {
        return Err(format!("the relay refused {}: {}", crate::display_text(&local.filename), refusal(response).await));
    }
    let body = response.bytes().await.map_err(|e| format!("upload of {}: {e}", local.filename))?;
    let descriptor: Descriptor =
        serde_json::from_slice(&body).map_err(|_| format!("upload of {}: the relay's answer is not a blob descriptor", crate::display_text(&local.filename)))?;
    check_descriptor(&descriptor, local, relay)?;
    Ok(descriptor)
}

/// §2.5: the descriptor names the bytes sent, under a local media URL.
pub fn check_descriptor(d: &Descriptor, local: &Local, relay: &str) -> Result<()> {
    let name = crate::display_text(&local.filename);
    if d.sha256 != local.sha256 || d.size != local.size {
        return Err(format!("upload of {name}: the relay stored different bytes (hash or size differ)"));
    }
    if !ta::is_local_media_url(&d.url, relay, &local.sha256) {
        return Err(format!("upload of {name}: the relay returned a media URL outside this relay"));
    }
    if d.mime.trim().is_empty() || d.mime.contains(char::is_whitespace) {
        return Err(format!("upload of {name}: the relay returned no type"));
    }
    Ok(())
}

/// `thumb`, kept only when it is a local `/media/<sha256>.thumb.<ext>` of the same blob (§2.5).
pub fn local_thumb(d: &Descriptor, relay: &str) -> Option<String> {
    let thumb = d.thumb.as_deref()?;
    let path = match thumb.strip_prefix("/media/") {
        Some(rest) => rest,
        None => thumb.strip_prefix(ta::media_origin(relay)?.as_str())?.strip_prefix("/media/")?,
    };
    let ext = path.strip_prefix(&d.sha256)?.strip_prefix(".thumb.")?;
    let ok = (1..=8).contains(&ext.len()) && ext.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit());
    ok.then(|| thumb.to_owned())
}

/// Where fetched files land (§4.6): the default directory under the home, created 0700 with no
/// symlink on the way, or an existing `--out` directory that is not itself a symlink.
pub fn destination_dir(home_team_dir: &Path, channel: &str, out: Option<&Path>) -> Result<PathBuf> {
    if let Some(dir) = out {
        let meta = fs::symlink_metadata(dir).map_err(|e| format!("{}: {e}", maxplayer_display(dir)))?;
        if meta.file_type().is_symlink() || !meta.is_dir() {
            return Err(format!("{}: not a directory (a symlinked directory is refused)", maxplayer_display(dir)));
        }
        return Ok(dir.to_path_buf());
    }
    let files = home_team_dir.join("files");
    let dir = files.join(channel);
    for d in [&files, &dir] {
        match fs::symlink_metadata(d) {
            Ok(m) if m.file_type().is_symlink() || !m.is_dir() => {
                return Err(format!("{}: not a directory (home directories must not be symlinks)", maxplayer_display(d)));
            }
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                fs::DirBuilder::new().mode(0o700).create(d).map_err(|e| format!("{}: {e}", maxplayer_display(d)))?;
            }
            Err(e) => return Err(format!("{}: {e}", maxplayer_display(d))),
        }
    }
    Ok(dir)
}

/// What is at a destination path.
#[derive(Debug, PartialEq, Eq)]
pub enum Existing {
    None,
    /// A regular file with exactly these bytes; `head` is its first bytes, read from the same open
    /// file as the hash, for the type check.
    Same { head: Vec<u8> },
    /// A symlink, a directory or other bytes: never overwritten.
    Other,
}

/// The bytes of a regular file at `path` (no symlink followed) when they are exactly `size`
/// bytes with this SHA-256; read once, from one open file.
pub fn read_verified(path: &Path, sha256: &str, size: u64) -> Option<Vec<u8>> {
    let mut file = OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK).open(path).ok()?;
    let meta = file.metadata().ok()?;
    if !meta.file_type().is_file() || meta.len() != size {
        return None;
    }
    let mut bytes = Vec::with_capacity(size as usize);
    (&mut file).take(size + 1).read_to_end(&mut bytes).ok()?;
    (bytes.len() as u64 == size && hex::encode(Sha256::digest(&bytes)) == sha256).then_some(bytes)
}

/// Inspect `path` without following a symlink.
pub fn existing(path: &Path, sha256: &str, size: u64) -> Existing {
    let file = OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK).open(path);
    let mut file = match file {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            // A dangling symlink is still something at the path.
            return if fs::symlink_metadata(path).is_ok() { Existing::Other } else { Existing::None };
        }
        Err(_) => return Existing::Other,
    };
    match file.metadata() {
        Ok(m) if m.file_type().is_file() && m.len() == size => {}
        _ => return Existing::Other,
    }
    let mut hasher = Sha256::new();
    let mut head = Vec::with_capacity(ta::SNIFF_BYTES);
    let mut buf = vec![0u8; 256 * 1024];
    let mut n = 0u64;
    loop {
        match file.read(&mut buf) {
            Ok(0) => break,
            Ok(k) => {
                if head.len() < ta::SNIFF_BYTES {
                    head.extend_from_slice(&buf[..k.min(ta::SNIFF_BYTES - head.len())]);
                }
                hasher.update(&buf[..k]);
                n += k as u64;
            }
            Err(_) => return Existing::Other,
        }
    }
    if n == size && hex::encode(hasher.finalize()) == sha256 { Existing::Same { head } } else { Existing::Other }
}

/// A downloaded attachment.
#[derive(Debug, Clone)]
pub struct Placed {
    pub path: PathBuf,
    /// The MIME the bytes were re-sniffed as.
    pub mime: String,
    /// Reused an existing identical file; nothing was downloaded.
    pub reused: bool,
}

/// Remove a temporary file when dropped unless it was disarmed.
struct Temp(Option<PathBuf>);
impl Drop for Temp {
    fn drop(&mut self) {
        if let Some(p) = self.0.take() {
            let _ = fs::remove_file(p);
        }
    }
}

fn sniffed_class(head: &[u8]) -> Option<(Class, String)> {
    match ta::classify(head) {
        Sniff::Accepted { class, mime } => Some((class, mime)),
        Sniff::Refused(_) => None,
    }
}

/// §4.5 and §4.6: an identical file already at `<dir>/<x>.<ext>` is reused; otherwise the blob is
/// streamed into a private temporary file in `dir`, cut off at `size`, checked for hash, length
/// and type, and linked into place (never replacing anything).
pub async fn download(
    client: &reqwest::Client,
    origin: &str,
    keys: &Keys,
    relay: &str,
    imeta: &Imeta,
    dir: &Path,
) -> Result<Placed> {
    let expected = imeta.class();
    let guess = dir.join(format!("{}.{}", imeta.sha256, ta::extension(&imeta.mime)));
    match existing(&guess, &imeta.sha256, imeta.size) {
        Existing::Same { head } => return reuse(&guess, &head, expected),
        Existing::Other => return Err(format!("{} exists and is not this attachment", maxplayer_display(&guess))),
        Existing::None => {}
    }
    if imeta.size > ta::MAX_FETCH_BYTES {
        return Err("over the 500 MB fetch limit".into());
    }
    let mut nonce = [0u8; 8];
    getrandom::fill(&mut nonce).map_err(|e| format!("random: {e}"))?;
    let temp_path = dir.join(format!(".{}.{}.part", imeta.sha256, hex::encode(nonce)));
    let mut temp = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&temp_path)
        .map_err(|e| format!("{}: {e}", maxplayer_display(&temp_path)))?;
    let guard = Temp(Some(temp_path.clone()));
    let ext = imeta.url.rsplit('.').next().unwrap_or("bin");
    let auth = ta::blossom_auth(keys, ta::Verb::Get, &imeta.sha256, relay)?;
    let mut response = client
        .get(format!("{origin}/media/{}.{ext}", imeta.sha256))
        .header("authorization", auth)
        .send()
        .await
        .map_err(|e| format!("download: {e}"))?;
    if !response.status().is_success() {
        return Err(format!("download refused: {}", refusal(response).await));
    }
    let mut hasher = Sha256::new();
    let mut len = 0u64;
    let mut head = Vec::with_capacity(ta::SNIFF_BYTES);
    while let Some(chunk) = response.chunk().await.map_err(|e| format!("download: {e}"))? {
        len += chunk.len() as u64;
        if len > imeta.size {
            return Err("hash mismatch (the relay sent more bytes than the message names)".into());
        }
        if head.len() < ta::SNIFF_BYTES {
            let take = (ta::SNIFF_BYTES - head.len()).min(chunk.len());
            head.extend_from_slice(&chunk[..take]);
        }
        hasher.update(&chunk);
        temp.write_all(&chunk).map_err(|e| format!("{}: {e}", maxplayer_display(&temp_path)))?;
    }
    if len != imeta.size || hex::encode(hasher.finalize()) != imeta.sha256 {
        return Err("hash mismatch".into());
    }
    let Some((class, mime)) = sniffed_class(&head).filter(|(c, _)| *c == expected) else {
        return Err("type mismatch".into());
    };
    temp.sync_all().map_err(|e| format!("{}: {e}", maxplayer_display(&temp_path)))?;
    drop(temp);
    let _ = class;
    let path = dir.join(format!("{}.{}", imeta.sha256, ta::extension(&mime)));
    match fs::hard_link(&temp_path, &path) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            // Something appeared there meanwhile: reuse only the very same bytes.
            if !matches!(existing(&path, &imeta.sha256, imeta.size), Existing::Same { .. }) {
                return Err(format!("{} exists and is not this attachment", maxplayer_display(&path)));
            }
        }
        Err(e) => return Err(format!("{}: {e}", maxplayer_display(&path))),
    }
    drop(guard);
    Ok(Placed { path, mime, reused: false })
}

/// An identical file already in place: its type, from the bytes [`existing`] hashed.
fn reuse(path: &Path, head: &[u8], expected: Class) -> Result<Placed> {
    let Some((_, mime)) = sniffed_class(head).filter(|(c, _)| *c == expected) else {
        return Err("type mismatch".into());
    };
    Ok(Placed { path: path.to_path_buf(), mime, reused: true })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn png_bytes() -> Vec<u8> {
        let mut b = vec![0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a, 0, 0, 0, 13, b'I', b'H', b'D', b'R'];
        b.resize(300, 7);
        b
    }

    #[test]
    fn inspect_refuses_symlinks_directories_and_relay_refused_kinds() {
        let dir = tempfile::tempdir().unwrap();
        let png = dir.path().join("photo.png");
        fs::write(&png, png_bytes()).unwrap();
        let local = inspect(&png).unwrap();
        assert_eq!((local.class, local.mime.as_str(), local.size), (Class::Image, "image/png", 300));
        assert_eq!(local.sha256, hex::encode(Sha256::digest(png_bytes())));
        assert_eq!(local.filename, "photo.png");
        std::os::unix::fs::symlink(&png, dir.path().join("link.png")).unwrap();
        assert!(inspect(&dir.path().join("link.png")).unwrap_err().contains("symlink"));
        assert!(inspect(dir.path()).unwrap_err().contains("not a regular file"));
        // An executable is on the relay's deny list.
        let elf = dir.path().join("tool");
        let mut bytes = vec![0x7f, b'E', b'L', b'F', 2, 1, 1, 0];
        bytes.resize(64, 0);
        bytes[16] = 2;
        fs::write(&elf, bytes).unwrap();
        assert!(inspect(&elf).unwrap_err().contains("not accepted by the relay"));
        let text = dir.path().join("notes.txt");
        fs::write(&text, b"hello").unwrap();
        let local = inspect(&text).unwrap();
        assert_eq!((local.class, local.mime.as_str()), (Class::File, "application/octet-stream"));
    }

    #[test]
    fn descriptors_must_name_the_bytes_sent_on_this_relay() {
        let dir = tempfile::tempdir().unwrap();
        let png = dir.path().join("photo.png");
        fs::write(&png, png_bytes()).unwrap();
        let local = inspect(&png).unwrap();
        let relay = "wss://relay.example";
        let d = |url: String, sha256: &str, size: u64| Descriptor {
            url,
            sha256: sha256.into(),
            size,
            mime: "image/png".into(),
            dim: None,
            blurhash: None,
            thumb: None,
            duration: None,
        };
        let x = local.sha256.clone();
        assert!(check_descriptor(&d(format!("/media/{x}.png"), &x, 300), &local, relay).is_ok());
        assert!(check_descriptor(&d(format!("https://relay.example/media/{x}.png"), &x, 300), &local, relay).is_ok());
        assert!(check_descriptor(&d(format!("https://evil.example/media/{x}.png"), &x, 300), &local, relay).is_err());
        assert!(check_descriptor(&d(format!("/media/{x}.png?a"), &x, 300), &local, relay).is_err());
        assert!(check_descriptor(&d(format!("/media/{x}.png"), &x, 301), &local, relay).is_err());
        assert!(check_descriptor(&d(format!("/media/{}.png", "a".repeat(64)), &"a".repeat(64), 300), &local, relay).is_err());
        let mut with_thumb = d(format!("/media/{x}.png"), &x, 300);
        with_thumb.thumb = Some(format!("/media/{x}.thumb.webp"));
        assert!(local_thumb(&with_thumb, relay).is_some());
        with_thumb.thumb = Some(format!("https://cdn.example/media/{x}.thumb.webp"));
        assert!(local_thumb(&with_thumb, relay).is_none());
        with_thumb.thumb = Some(format!("/media/{}.thumb.webp", "a".repeat(64)));
        assert!(local_thumb(&with_thumb, relay).is_none());
    }

    #[test]
    fn destinations_refuse_symlinks_and_never_overwrite() {
        let home = tempfile::tempdir().unwrap();
        let team = home.path().join("team");
        fs::create_dir(&team).unwrap();
        let dir = destination_dir(&team, "ch", None).unwrap();
        assert!(dir.ends_with("files/ch"));
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(fs::metadata(&dir).unwrap().permissions().mode() & 0o777, 0o700);
        let elsewhere = tempfile::tempdir().unwrap();
        let link = home.path().join("out");
        std::os::unix::fs::symlink(elsewhere.path(), &link).unwrap();
        assert!(destination_dir(&team, "ch", Some(&link)).is_err());
        assert!(destination_dir(&team, "ch", Some(elsewhere.path())).is_ok());
        let x = hex::encode(Sha256::digest(b"abc"));
        let path = dir.join(format!("{x}.bin"));
        assert_eq!(existing(&path, &x, 3), Existing::None);
        fs::write(&path, b"abc").unwrap();
        assert_eq!(existing(&path, &x, 3), Existing::Same { head: b"abc".to_vec() });
        assert_eq!(read_verified(&path, &x, 3).as_deref(), Some(&b"abc"[..]));
        assert_eq!(read_verified(&path, &x, 4), None);
        fs::write(&path, b"abd").unwrap();
        assert_eq!(existing(&path, &x, 3), Existing::Other);
        fs::remove_file(&path).unwrap();
        std::os::unix::fs::symlink(elsewhere.path().join("nothing"), &path).unwrap();
        assert_eq!(existing(&path, &x, 3), Existing::Other);
    }

    #[test]
    fn sizes_read_like_the_relays_limits() {
        assert_eq!(human_size(999), "999 B");
        assert_eq!(human_size(12_000), "12 KB");
        assert_eq!(human_size(50 * 1024 * 1024), "50.0 MB");
    }
}
