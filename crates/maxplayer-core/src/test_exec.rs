//! Test-only: write a file a test is about to execute without this process ever holding it open for
//! writing.
//!
//! Linux refuses to exec a file while any descriptor open for writing on it exists (`ETXTBSY`, "Text
//! file busy"). Tests run on many threads, and a thread that spawns a child hands that child a copy
//! of the whole descriptor table, which stays open until the child calls `exec`. A file written
//! here with `std::fs::write` can therefore still be open for writing in another test's
//! half-started child after our own handle is closed, and executing it at once fails at random
//! under load (`could not run …/docker: Text file busy (os error 26)`). Closing, `fsync`, a
//! temporary name plus `rename` (same inode) or a retry in the test cannot rule that out, and the
//! exec under test happens in production code. So a short-lived child writes the file instead and
//! is waited for: this process only ever holds the pipe into it, so nothing forked from here can
//! inherit a writer on the file.
//!
//! Same helper as `crates/maxplayer/src/test_exec.rs`; test modules are not shared across crates.

use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};

/// [`write_from_child`], then mode 0755.
pub(crate) fn write_executable(path: impl AsRef<Path>, contents: impl AsRef<[u8]>) {
    use std::os::unix::fs::PermissionsExt;
    let path = path.as_ref();
    write_from_child(path, contents);
    // A mode change needs no descriptor open for writing.
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).expect("chmod 0755");
}

/// Write `contents` to `path` as `std::fs::write` does (created, or truncated in place, keeping the
/// same file), but from a child process that has exited when this returns.
pub(crate) fn write_from_child(path: impl AsRef<Path>, contents: impl AsRef<[u8]>) {
    let path = path.as_ref();
    // `>|`: overwrite even under `noclobber`.
    let mut child = Command::new("/bin/sh")
        .args(["-c", r#"exec cat >| "$1""#, "write-from-child"])
        .arg(path)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn /bin/sh to write the file");
    let mut stdin = child.stdin.take().expect("piped stdin");
    // A writer that failed early closes the pipe: still reap it and report its own error below.
    let piped = stdin.write_all(contents.as_ref());
    drop(stdin);
    let output = child.wait_with_output().expect("wait for the writer");
    assert!(
        output.status.success(),
        "writing {} failed ({}): {}",
        path.display(),
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    if let Err(error) = piped {
        panic!("piping the contents of {} failed: {error}", path.display());
    }
}

#[cfg(test)]
mod tests {
    /// The file is written whole (binary-safe), in place when it exists, and is executable; a
    /// writer that cannot open the file is reported with its own error, not a broken pipe.
    #[test]
    fn writes_the_bytes_in_place_and_marks_them_executable() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("tool");
        let bytes: Vec<u8> = (0..=255u8).cycle().take(200_000).collect();
        super::write_executable(&path, &bytes);
        assert_eq!(std::fs::read(&path).unwrap(), bytes);
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o755
        );
        let inode = std::fs::metadata(&path).unwrap().ino();
        super::write_executable(&path, "#!/bin/sh\necho ran\n");
        assert_eq!(
            std::fs::metadata(&path).unwrap().ino(),
            inode,
            "rewritten in place, like std::fs::write"
        );
        let out = std::process::Command::new(&path).output().unwrap();
        assert_eq!(out.stdout, b"ran\n");

        let missing = dir.path().join("no-such-dir").join("tool");
        let failed = std::panic::catch_unwind(|| super::write_from_child(&missing, &bytes))
            .expect_err("a missing directory fails");
        let message = failed.downcast_ref::<String>().cloned().unwrap_or_default();
        assert!(
            message.contains("writing") && message.contains("no-such-dir"),
            "{message}"
        );
    }
}
