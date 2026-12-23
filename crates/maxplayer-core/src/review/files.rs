//! File diagnostics are display data, never payment or override authority.
//! Only fixed reason codes and a bounded Git path cross the signing boundary.
use super::*;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FileReason {
    Symlink,
    Submodule,
    ImageUnreadable,
    PdfUnreadable,
    PdfEncryption,
    FontInvalid,
    ReviewLimit,
}

impl FileReason {
    fn code(self) -> &'static str {
        match self {
            Self::ReviewLimit => "input_too_large",
            _ => "unsupported_input",
        }
    }

    fn action(self) -> &'static str {
        match self {
            Self::Symlink => "Symlinks are not supported. Replace the link with a regular file.",
            Self::Submodule => "Git submodules are not supported. Include regular files instead.",
            Self::ImageUnreadable => "Image could not be decoded for screening. Re-export it as a supported image.",
            Self::PdfUnreadable => "PDF is unreadable or uses unsupported features. Re-export a simpler PDF.",
            Self::PdfEncryption => "PDF encryption marker detected. Provide an unencrypted PDF.",
            Self::FontInvalid => "Font failed validation. Replace it with a valid web or OpenType font.",
            Self::ReviewLimit => "Review size or processing limit exceeded. Reduce the file size or delivery scope.",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FileIssue {
    pub path: String,
    pub side: FileSide,
    pub reason: FileReason,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FileSide {
    Old,
    New,
}

impl FileIssue {
    fn valid(&self) -> bool {
        self.path.len() <= 4096
            && maxplayer_private_protocol::validate_path(&self.path).is_ok()
            && serde_json::to_vec(self).is_ok_and(|v| v.len() <= MAX_REVIEW_BYTES / 2)
    }

    pub(super) fn matches(&self, review: &Review) -> bool {
        review.status == "error"
            && review.subject.kind == JOB_RESULT_KIND
            && review.subject.commit.is_some()
            && review.error_code.as_deref() == Some(self.reason.code())
            && self.valid()
    }

    // Snapshot builders use string errors. Preserve the typed data across that
    // internal interface without exposing raw decoder or subprocess diagnostics.
    #[cfg(feature = "wallet")]
    pub(crate) fn snapshot(path: &str, side: FileSide, reason: FileReason) -> String {
        let issue = Self { path: path.into(), side, reason };
        if !issue.valid() {
            return reason.code().into();
        }
        format!("git-file:{}", serde_json::json!(issue))
    }

    #[cfg(feature = "wallet")]
    pub(crate) fn from_snapshot(error: &str) -> Option<(&'static str, Self)> {
        let issue: Self = serde_json::from_str(error.strip_prefix("git-file:")?).ok()?;
        issue.valid().then_some((issue.reason.code(), issue))
    }

    #[cfg(feature = "gateway")]
    pub(crate) fn detail(&self) -> String {
        format!("review: permanent input error ({}); {} No override. File (untrusted): {}",
            self.reason.code(), self.reason.action(), serde_json::json!(self))
    }
}

/// Render only canonical locally formatted diagnostics on a review hold. Never
/// infer authority from a seller failure, embedded message or filename.
#[cfg(feature = "wallet")]
pub(crate) fn issues(state: &str, detail: &str, turn: u32) -> Option<serde_json::Value> {
    use serde_json::json;
    if state == "input_refused" {
        let (_, data) = detail.split_once(" File (untrusted): ")?;
        let issue: FileIssue = serde_json::from_str(data).ok()?;
        if !issue.valid() || issue.detail() != detail {
            return None;
        }
        return Some(json!([{"path":issue.path,"side":issue.side,"reason":issue.reason,
            "action":issue.reason.action(),"override_available":false}]));
    }
    if state == "policy_refused" && detail.starts_with(VERDICT_REFUSED_PREFIX)
        && detail.contains(PARTIAL_GUIDANCE)
    {
        let (_, data) = detail.split_once(" Unscreened paths (untrusted): ")?;
        if data.len() > MAX_REVIEW_BYTES / 2 {
            return None;
        }
        let paths: Vec<String> = serde_json::from_str(data).ok()?;
        if paths.is_empty()
            || paths.iter().any(|p| maxplayer_private_protocol::validate_path(p).is_err())
            || serde_json::to_string(&paths).ok()? != data
        {
            return None;
        }
        let action = if turn == 1 {
            "Binary not fully screened. Ask the human before accepting this exact verdict, or request a replacement."
        } else {
            "Binary not fully screened. Request a replacement; later turns have no override."
        };
        return Some(json!(paths.iter().map(|path| json!({"path":path,"reason":"unscreened_binary",
            "action":action,"override_available":turn == 1})).collect::<Vec<_>>()));
    }
    None
}
