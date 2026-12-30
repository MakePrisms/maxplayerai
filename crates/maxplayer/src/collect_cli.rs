//! `maxplayer collect` — single-call buyer collect: verify integrity + pay; a git delivery stays in the buyer store.
//!
//! Thin adapter over [`maxplayer_core::collect`]. The money authority (spend gate, budget,
//! single-redeem, mint-compat) lives in the core path; this only parses args and renders the
//! outcome. Never echoes the secret key.

use std::io::Write;
use std::path::PathBuf;

const SUCCESS: i32 = 0;
const USAGE_ERROR: i32 = 1;
const RUNTIME_ERROR: i32 = 2;

struct Opts {
    turn: Option<u32>,
    accept_unscanned_verdict: Option<String>,
    accept_review_verdict: Option<String>,
    job_id: String,
    out: Option<String>,
    home: Option<PathBuf>,
}

fn parse(args: &[String]) -> Result<Opts, String> {
    let mut job_id: Option<String> = None;
    let mut out: Option<String> = None;
    let mut home: Option<PathBuf> = None;
    let mut turn = None;
    let mut accept_unscanned_verdict = None;
    let mut accept_review_verdict = None;
    let mut idx = 0;
    while idx < args.len() {
        match args[idx].as_str() {
            "--turn" => {
                idx += 1;
                turn = Some(
                    args.get(idx)
                        .and_then(|v| v.parse::<u32>().ok())
                        .filter(|t| *t > 0)
                        .ok_or("--turn requires a positive number")?,
                );
            }
            "--accept-unscanned-verdict" => {
                idx += 1;
                let id = args
                    .get(idx)
                    .ok_or("--accept-unscanned-verdict requires a value")?;
                maxplayer_core::review::validate_accept_review_verdict(Some(id))?;
                accept_unscanned_verdict = Some(id.clone());
            }
            "--out" => {
                idx += 1;
                out = Some(args.get(idx).ok_or("--out requires a value")?.clone());
            }
            "--accept-review-verdict" => {
                idx += 1;
                let id = args
                    .get(idx)
                    .ok_or("--accept-review-verdict requires a value")?;
                maxplayer_core::review::validate_accept_review_verdict(Some(id))?;
                accept_review_verdict = Some(id.clone());
            }
            "--home" => {
                idx += 1;
                home = Some(PathBuf::from(
                    args.get(idx).ok_or("--home requires a value")?,
                ));
            }
            other if other.starts_with('-') => return Err(format!("unknown flag {other}")),
            other if job_id.is_none() => job_id = Some(other.to_owned()),
            other => return Err(format!("unexpected argument {other}")),
        }
        idx += 1;
    }
    Ok(Opts {
        turn,
        accept_unscanned_verdict,
        accept_review_verdict,
        job_id: job_id.ok_or("collect requires <job_id>")?,
        out,
        home,
    })
}

fn usage(err: &mut dyn Write) {
    let _ = writeln!(
        err,
        "Usage:\n\
         \x20 maxplayer collect <job_id> [--turn N] [--out <folder>] [--accept-unscanned-verdict <id>] [--accept-review-verdict <verdict-event-id>] [--home <path>]\n\
         \n\
         Accepts the delivered claim if no bind exists yet, verifies the delivery integrity\n\
         (delivered branch must tip at the accepted commit), settles under the payment mode the\n\
         offer and the claim agreed on. A git delivery stays in the buyer store (nothing is written;\n\
         read it with `maxplayer delivery show`, extract it with `maxplayer delivery extract`); an\n\
         inline answer is written to <home>/results/<job_id>/answer.txt (--out names that folder).\n\
         A priced job (payment=sat) pays the seller through the sealed money path; a free job\n\
         (payment=none) pays nothing and opens no wallet. Idempotent: re-collecting\n\
         never pays twice. The buyer daemon runs this settle on its own;\n\
         this command is the manual trigger (a failed settle, an unfinished delivery review).\n\
         Exit codes: 0 success, 1 usage error, 2 runtime error"
    );
}

/// Entry from `cli::run` for `maxplayer collect ...`.
///
/// Money ops are owned by the buyer daemon (exclusive home lock, single wallet + budget + reservation
/// ledger). This command routes `collect` over the daemon socket (connect-or-spawn) rather than
/// opening the wallet itself — so a CLI collect can never pay outside the daemon path or race a
/// concurrent MCP/daemon melt.
#[cfg(feature = "wallet")]
pub fn run(args: &[String], out: &mut dyn Write, err: &mut dyn Write) -> i32 {
    use maxplayer_core::home;

    // #570: a sole `--help` prints usage to STDOUT and exits 0 before any parse, home bootstrap, or
    // daemon connect-or-spawn.
    if crate::cli::is_help_request(args) {
        usage(out);
        return SUCCESS;
    }

    let opts = match parse(args) {
        Ok(opts) => opts,
        Err(message) => {
            let _ = writeln!(err, "{message}");
            usage(err);
            return USAGE_ERROR;
        }
    };

    let root = match opts.home {
        Some(path) => path,
        None => match home::default_home_dir() {
            Ok(path) => path,
            Err(error) => {
                let _ = writeln!(err, "{error}");
                return RUNTIME_ERROR;
            }
        },
    };
    let home = match home::bootstrap(&root) {
        Ok(home) => home,
        Err(error) => {
            let _ = writeln!(err, "{error}");
            return RUNTIME_ERROR;
        }
    };

    let params = serde_json::json!({ "turn":opts.turn, "accept_unscanned_verdict":opts.accept_unscanned_verdict,"job_id": opts.job_id, "out": opts.out, "accept_review_verdict": opts.accept_review_verdict });
    let body = match crate::daemon::ensure_then_call(&home, "collect", params) {
        Ok(body) => body,
        Err(message) => {
            let _ = writeln!(err, "{message}");
            return RUNTIME_ERROR;
        }
    };

    let rendered = body.to_string();
    // Defense in depth: never let the secret key appear on stdout (the daemon never returns it).
    if let Ok(secret) = home::read_secret_key_hex(&home) {
        if !secret.is_empty() && rendered.contains(&secret) {
            let _ = writeln!(err, "collect refused: response would echo secret key");
            return RUNTIME_ERROR;
        }
    }
    let _ = writeln!(out, "{rendered}");
    SUCCESS
}

#[cfg(not(feature = "wallet"))]
pub fn run(args: &[String], out: &mut dyn Write, err: &mut dyn Write) -> i32 {
    // #570: `--help` succeeds to STDOUT even on a buyer-only build (help is feature-independent).
    if crate::cli::is_help_request(args) {
        usage(out);
        return SUCCESS;
    }
    if parse(args).is_err() {
        usage(err);
        return USAGE_ERROR;
    }
    let _ = writeln!(err, "maxplayer collect requires the wallet feature");
    USAGE_ERROR
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn unscanned_is_not_a_prompt_override() {
        let id = "2a".repeat(32);
        let args = vec![
            "aa".repeat(32),
            "--turn".into(),
            "2".into(),
            "--accept-unscanned-verdict".into(),
            id.clone(),
        ];
        let opts = parse(&args).unwrap();
        assert_eq!(opts.accept_unscanned_verdict, Some(id));
        assert_eq!(opts.turn, Some(2));
        assert_eq!(opts.accept_review_verdict, None);
    }

    #[test]
    fn accept_review_verdict_flag_parsing() {
        let args = ["job", "--accept-review-verdict", &"a".repeat(64)].map(String::from);
        assert_eq!(
            parse(&args).unwrap().accept_review_verdict,
            Some("a".repeat(64))
        );
        let args = ["job"].map(String::from);
        assert_eq!(parse(&args).unwrap().accept_review_verdict, None);
        for value in ["no", "0.5", "-1", "1000001"] {
            let args = ["job", "--accept-review-verdict", value].map(String::from);
            assert!(parse(&args).err().unwrap().contains("64 lowercase hex"));
        }
        let args = ["job", "--accept-review-verdict"].map(String::from);
        assert!(parse(&args).err().unwrap().contains("requires a value"));
    }
}
