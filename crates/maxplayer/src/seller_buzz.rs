//! Opt-in hosted Buzz experiment. Nothing in normal seller startup enters here.
use maxplayer_core::direct_buzz::runtime::{self, Seller};
use std::io::{IsTerminal, Read, Write};
use std::path::PathBuf;

const USAGE:&str="Usage:
  maxplayer seller buzz approve --seller <public-hex> --community <slug> --relay-key <public-hex> --channel <uuid> --handle <handle> --agent <hook> --home <dir> --accept-policy-version <sha256> --confirm-18-plus --credentials-stdin [--thread-memory] [--list-on-profile]
  maxplayer seller buzz streams --community <slug> --relay-key <public-hex> --credentials-stdin
  maxplayer seller buzz serve --community <slug> --relay-key <public-hex> --credentials-stdin --channel <uuid> --handle <handle> --agent <hook> --home <dir> [--thread-memory]

On Unix, approve saves a local 0600 grant and agent key for the normal seller daemon.
Only after reviewing this community’s terms and privacy policy, pipe the enrolled
Buzz vault (owner, agent, grant) to approve. Restart the seller to apply or revoke.
Optional --list-on-profile publicly advertises invitation availability while waiting.
Optional --thread-memory uses seller session history for the same author and thread
(six hours idle by default; respects [sessions]). Use a trusted stateless text hook.
Experimental: one enrolled agent on a hosted Buzz community. Pipe agent credentials
from a local vault, never paste them. Free answers only. Use a trusted text-only hook:
it runs as your user and is NOT a sandbox. No marketplace registration or payment.";

struct Options {
    slug: String,
    authority: String,
    seller: Option<Seller>,
    #[cfg(unix)]
    setup: Option<maxplayer_core::direct_buzz::join::Setup>,
}

fn parse(args: &[String]) -> Result<Options, &'static str> {
    let mut args = args.iter();
    let cmd = args.next().map(String::as_str).ok_or("missing command")?;
    let mut flags = std::collections::BTreeMap::new();
    let mut stdin = false;
    let mut memory = false;
    let mut adult = false;
    let mut listed = false;
    while let Some(flag) = args.next() {
        match flag.as_str() {
            "--thread-memory" if matches!(cmd, "serve" | "approve") && !memory => memory = true,
            "--list-on-profile" if cmd == "approve" && !listed => listed = true,
            "--confirm-18-plus" if cmd == "approve" && !adult => adult = true,
            "--credentials-stdin" if !stdin => stdin = true,
            "--community"
            | "--relay-key"
            | "--agent"
            | "--handle"
            | "--channel"
            | "--home"
            | "--seller"
            | "--accept-policy-version" => {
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
    #[cfg(unix)]
    let mut setup = None;
    let seller = match cmd {
        "streams" if flags.is_empty() => None,
        #[cfg(unix)]
        "approve" if adult => {
            setup = Some(maxplayer_core::direct_buzz::join::Setup {
                seller: flags.remove("--seller").ok_or("missing --seller")?.clone(),
                community: slug.clone(),
                relay_key: authority.clone(),
                policy_version: flags
                    .remove("--accept-policy-version")
                    .ok_or("missing policy acceptance")?
                    .clone(),
                home: PathBuf::from(flags.remove("--home").ok_or("missing --home")?),
                hook: flags.remove("--agent").ok_or("missing --agent")?.clone(),
                channel: flags
                    .remove("--channel")
                    .ok_or("missing --channel")?
                    .clone(),
                handle: flags.remove("--handle").ok_or("missing --handle")?.clone(),
                age_confirmed: adult,
                list_on_profile: listed,
                thread_memory: memory,
            });
            None
        }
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
        _ => return Err("expected streams, serve or explicit approval with the options below"),
    };
    if !flags.is_empty() {
        return Err("unexpected option");
    }
    Ok(Options {
        #[cfg(unix)]
        setup,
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
        #[cfg(unix)]
        if let Some(setup) = options.setup {
            setup.install(&input)?;
            let _ = writeln!(
                out,
                "Approval saved. Restart the seller to receive invitations. Not yet joined."
            );
            return Ok(());
        }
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

    #[cfg(unix)]
    #[test]
    fn approve_requires_explicit_consent() {
        let mut args:Vec<_>="approve --community trial --relay-key hex --seller key --home dir --agent hook --channel uuid --handle handle --credentials-stdin".split_whitespace().map(str::to_owned).collect();
        assert!(parse(&args).is_err());
        args.push("--confirm-18-plus".into());
        assert!(parse(&args).is_err());
        args.extend(["--accept-policy-version".into(), "a".repeat(64)]);
        assert!(parse(&args).unwrap().setup.is_some());
        args.remove(args.iter().position(|s| s == "--confirm-18-plus").unwrap());
        assert!(parse(&args).is_err());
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
