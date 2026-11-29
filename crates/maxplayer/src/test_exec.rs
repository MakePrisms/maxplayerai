//! Test-only: write a file a test is about to execute without this process ever holding it open for
//! writing.
//!
//! Linux refuses to exec a file while any descriptor open for writing on it exists (`ETXTBSY`, "Text
//! file busy"). Tests run on many threads, and a thread that spawns a child hands that child a copy
//! of the whole descriptor table, which stays open until the child calls `exec`. A file written
//! here with `std::fs::write` or `std::fs::copy` can therefore still be open for writing in another
//! test's half-started child after our own handle is closed, and executing it at once fails at
//! random under load. Closing, `fsync`, unique names or a retry cannot rule that out from inside
//! this process. So a short-lived child writes the file instead and is waited for: this process
//! only ever holds the pipe into it, so nothing forked from here can inherit a writer on the file.

use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};

/// [`write_from_child`], then mode 0755.
pub(crate) fn write_executable(path: &Path, contents: impl AsRef<[u8]>) {
    use std::os::unix::fs::PermissionsExt;
    write_from_child(path, contents.as_ref());
    // A mode change needs no descriptor open for writing.
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).expect("chmod 0755");
}

/// Write `contents` to `path` as `std::fs::write` does (created, or truncated in place, keeping the
/// same file), but from a child process that has exited when this returns.
pub(crate) fn write_from_child(path: &Path, contents: &[u8]) {
    let mut child = Command::new("/bin/sh")
        .args(["-c", r#"exec cat > "$1""#, "write-from-child"])
        .arg(path)
        .stdin(Stdio::piped())
        .spawn()
        .expect("spawn /bin/sh to write the file");
    let mut stdin = child.stdin.take().expect("piped stdin");
    stdin.write_all(contents).expect("pipe the contents");
    drop(stdin);
    let status = child.wait().expect("wait for the writer");
    assert!(
        status.success(),
        "writing {} failed: {status}",
        path.display()
    );
}

#[cfg(test)]
mod tests {
    /// The file is written whole (binary-safe), in place when it exists, and is executable.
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
    }
}
