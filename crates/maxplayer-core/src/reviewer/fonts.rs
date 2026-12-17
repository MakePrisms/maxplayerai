//! Passive asset validation, not content screening or a guarantee that the
//! original font is safe to install. Never execute a delivered file.
use std::io::Write;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

pub(super) fn recognized(bytes: &[u8]) -> bool {
    matches!(bytes.get(..4), Some(b"wOFF" | b"wOF2" | b"OTTO" | b"\0\x01\0\0"))
}

pub(super) fn validate(bytes: &[u8], deadline: Instant) -> Result<(), String> {
    if bytes.len() > 16 * 1024 * 1024 {
        return Err("input_too_large".into());
    }
    if bytes.len() < 12 {
        return Err("unsupported_input".into());
    }
    let deadline = deadline.min(Instant::now() + Duration::from_secs(5));
    let mut file = tempfile::NamedTempFile::new().map_err(|_| "input_unavailable")?;
    file.write_all(bytes).map_err(|_| "input_unavailable")?;
    // Trusted service PATH only. No shell, inherited secrets or diagnostic
    // output. OTS with no output argument validates and discards its result.
    let mut child = Command::new("prlimit")
        .env_clear()
        .env("PATH", std::env::var_os("PATH").ok_or("input_unavailable")?)
        .args(["--as=268435456", "--cpu=3", "--", "ots-sanitize"])
        .arg(file.path())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|_| "input_unavailable")?;
    loop {
        match child.try_wait() {
            Ok(Some(status)) if status.success() => return Ok(()),
            Ok(Some(status)) if status.code() == Some(1) => return Err("unsupported_input".into()),
            Ok(Some(_)) => return Err("input_unavailable".into()),
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(10)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return Err("input_unavailable".into());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn font_magic_is_not_validation() {
        for bytes in [b"wOFF", b"wOF2", b"OTTO", b"\0\x01\0\0"] {
            assert!(recognized(bytes));
            assert!(validate(bytes, Instant::now() + Duration::from_secs(1)).is_err());
        }
        assert!(!recognized(b"not a font"));
    }
}
