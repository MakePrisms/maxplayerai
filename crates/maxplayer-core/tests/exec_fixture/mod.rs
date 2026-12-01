//! Write a fixture a test is about to execute without this process ever holding it open for
//! writing.
//!
//! Linux refuses to exec a file while any descriptor open for writing on it exists (`ETXTBSY`, "Text
//! file busy"). The tests in a binary run on several threads, and a thread that spawns a child hands
//! that child a copy of the whole descriptor table until the child calls `exec`. A script written
//! here with `File::create` or `std::fs::write` can therefore still be open for writing in a
//! sibling test's half-started child after our own handle is closed, and the delivery executor's
//! spawn fails at random under load (`delivery push child could not start: …/child.sh: Text file
//! busy (os error 26)`). Closing, `fsync`, a temporary name plus `rename` (same inode) or a retry
//! in the test cannot rule that out, and the exec under test is production code. So a short-lived
//! child writes the file and is waited for: this process only ever holds the pipe into it.
//!
//! Same helper as `src/test_exec.rs` (unit tests) and `crates/maxplayer/src/test_exec.rs`;
//! integration test binaries cannot reach `#[cfg(test)]` code in the library.
#![allow(dead_code)]

use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};

/// [`write_from_child`], then mode 0755.
pub fn write_executable(path: impl AsRef<Path>, contents: impl AsRef<[u8]>) {
    use std::os::unix::fs::PermissionsExt;
    let path = path.as_ref();
    write_from_child(path, contents);
    // A mode change needs no descriptor open for writing.
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).expect("chmod 0755");
}

/// Write `contents` to `path` as `std::fs::write` does (created, or truncated in place, keeping the
/// same file), but from a child process that has exited when this returns.
pub fn write_from_child(path: impl AsRef<Path>, contents: impl AsRef<[u8]>) {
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
