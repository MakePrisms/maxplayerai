//! Opt-in hosted Buzz experiment. Nothing in normal seller startup enters here.
use maxplayer_core::direct_buzz::runtime::{self, Seller};
use std::io::{IsTerminal, Read, Write};
use std::path::PathBuf;

const USAGE:&str="Usage:
  maxplayer seller buzz streams --community <slug> --relay-key <public-hex> --credentials-stdin
  maxplayer seller buzz serve --community <slug> --relay-key <public-hex> --credentials-stdin --channel <uuid> --handle <handle> --agent <hook> --home <dir> [--thread-memory]

Optional --thread-memory uses seller session history for the same author and thread
(six hours idle by default; respects [sessions]). Use a trusted stateless text hook.
Experimental: one enrolled agent on a hosted Buzz community. Pipe agent credentials
from a local vault, never paste them. Free answers only. Use a trusted text-only hook:
it runs as your user and is NOT a sandbox. No marketplace registration or payment.";

struct Options {
    slug: String,
    authority: String,
    seller: Option<Seller>,
}

fn parse(args: &[String]) -> Result<Options, &'static str> {
    let mut args = args.iter();
    let cmd = args.next().map(String::as_str).ok_or("missing command")?;
    let mut flags = std::collections::BTreeMap::new();
    let mut stdin = false;
    let mut memory = false;
    while let Some(flag) = args.next() {
        match flag.as_str() {
            "--thread-memory" if cmd == "serve" && !memory => memory = true,
            "--credentials-stdin" if !stdin => stdin = true,
            "--community" | "--relay-key" | "--agent" | "--handle" | "--channel" | "--home" => {
                let value = args
                    .next()
                    .filter(|s| !s.starts_with("--") && !s.is_empty())
                    .ok_or("missing option value")?;
                if flags.insert(flag.as_str(), value).is_some() {
                    return Err("duplicate option");
                }
            }
            _ => return Err("unexpected option"),
        }
    }
    if !stdin {
        return Err("missing --credentials-stdin");
    }
    let slug = flags
        .remove("--community")
        .ok_or("missing --community")?
        .clone();
    let authority = flags
        .remove("--relay-key")
        .ok_or("missing --relay-key")?
        .clone();
    let seller = match cmd {
        "streams" if flags.is_empty() => None,
        "serve" => {
            let home = PathBuf::from(flags.remove("--home").ok_or("missing --home")?);
            let channel = flags
                .remove("--channel")
                .ok_or("missing --channel")?
                .clone();
            let handle = flags.remove("--handle").ok_or("missing --handle")?.clone();
            let name = flags.remove("--agent").ok_or("missing --agent")?;
            Some(Seller::from_home(home, name, channel, handle)?.with_thread_memory(memory))
        }
        _ => return Err("expected streams or serve with the options below"),
    };
    Ok(Options {
        slug,
        authority,
        seller,
    })
}

fn credentials(reader: impl Read) -> Result<Vec<u8>, &'static str> {
    let mut buf = Vec::new();
    reader
        .take(16385)
        .read_to_end(&mut buf)
        .map_err(|_| "credential pipe failed")?;
    if buf.is_empty() || buf.len() > 16384 {
        return Err("empty or oversized credential input");
    }
    Ok(buf)
}

pub fn run(args: &[String], out: &mut dyn Write, err: &mut dyn Write) -> i32 {
    if crate::cli::is_help_request(args) {
        let _ = writeln!(out, "{USAGE}");
        return 0;
    }
    let options = match parse(args) {
        Ok(o) => o,
        Err(msg) => {
            let _ = writeln!(err, "{msg}\n{USAGE}");
            return 1;
        }
    };
    let start = || {
        if std::io::stdin().is_terminal() {
            return Err("use a vault pipe, not a terminal");
        }
        let input = credentials(std::io::stdin().lock())?;
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|_| "runtime startup failed")?;
        rt.block_on(runtime::run(
            &options.slug,
            &options.authority,
            input,
            options.seller,
            out,
        ))
    };
    match start() {
        Ok(()) => 0,
        Err(msg) => {
            let _ = writeln!(err, "seller buzz: {msg}");
            2
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn buzz_help_is_not_swallowed_by_parent() {
        let mut out = Vec::new();
        let mut err = Vec::new();
        let args = ["buzz".into(), "--help".into()];
        assert_eq!(crate::sell::run(&args, &mut out, &mut err), 0);
        assert!(
            String::from_utf8(out)
                .unwrap()
                .contains("--credentials-stdin")
        );
        assert!(err.is_empty());
    }

    #[test]
    fn explicit_only() {
        let mut args: Vec<_> = "streams --community example --relay-key abc"
            .split_whitespace()
            .map(str::to_owned)
            .collect();
        assert!(parse(&args).is_err());
        args.push("--credentials-stdin".into());
        assert!(parse(&args).unwrap().seller.is_none());
        args.push("--thread-memory".into());
        assert!(parse(&args).is_err());
        args.pop();
        args.push("--credentials-stdin".into());
        assert!(parse(&args).is_err());
        args.pop();
        args[0] = "serve".into();
        assert!(parse(&args).is_err());
        assert!(credentials(&[1; 16385][..]).is_err());
        assert!(credentials(&[][..]).is_err());
    }
}
