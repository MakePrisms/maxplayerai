//! Opt-in hosted Buzz enrollment, routing and sandbox controls.
#[cfg(unix)]
use maxplayer_core::direct_buzz::join;
use maxplayer_core::direct_buzz::runtime::{self, Seller};
use std::io::{IsTerminal, Read, Write};
use std::path::PathBuf;

#[cfg(unix)]
const USAGE:&str="Usage:
  maxplayer seller buzz sandbox enable --home <dir> --community <slug> --accept-provider-costs [--allow-members]
  maxplayer seller buzz sandbox status|revoke|disable --home <dir> --community <slug>
  maxplayer seller buzz status --home <dir>  (automatic membership records, not live health)
  maxplayer seller buzz leave --home <dir> --seller <public-hex> --community <slug> --confirm-leave
  maxplayer seller buzz enroll --home <dir> --seller <public-hex> --owner <public-hex> --confirm-owner-binding --credentials-stdin [--allow-unrestricted-owner]
  maxplayer seller buzz enroll --home <dir> --seller <public-hex> --owner <public-hex> --confirm-owner-binding --browser-proof-stdin [--allow-unrestricted-owner]
  maxplayer seller buzz join --home <dir> --seller <public-hex> --community <slug> --relay-key <public-hex> --accept-policy-version <sha256> --confirm-18-plus --invite-stdin [--allow-unrestricted-owner]
  maxplayer seller buzz profile --home <dir> --seller <public-hex> --community <slug> --relay-key <public-hex> --handle <handle>
  maxplayer seller buzz approve --seller <public-hex> --community <slug> --relay-key <public-hex> --channel <uuid> --handle <handle> --agent <hook> --home <dir> --accept-policy-version <sha256> --confirm-18-plus --credentials-stdin [--thread-memory] [--allow-unrestricted-owner]
  maxplayer seller buzz streams --home <dir> --community <slug> --relay-key <public-hex> --credentials-stdin
  maxplayer seller buzz serve --community <slug> --relay-key <public-hex> --credentials-stdin --channel <uuid> --handle <handle> --agent <hook> --home <dir> [--thread-memory]

Linux sandbox: stop the seller before enable or disable; restart to apply.
Enable stays on until revoked or disabled. Owner only by default. --allow-members
also admits stream members permitted by the seller's targeted buyer policy. Tasks and replies are externally screened. Provider usage may be
billable to the seller. Revoke while running to pause without restoring the hook.
Status reports local configuration, not connection health.

On Unix, --browser-proof-stdin reads only the JSON owner proof and offers a private
browser link on the controlling terminal. Join reads a private hosted invite URL.
Join and profile use buzz-enrollment.json. Profile publishes a public agent identity.
For streams, serve or approve use --use-enrollment instead of --credentials-stdin
to reuse the saved grant. Do not re-enroll to start a listener.

Unix enroll permanently binds this seller to the owner and replaces prior grants.
Pipe seller, owner, owner_signature (kind=27235) and session_token; no private keys.
For a Desktop ownership proof array in owner_signature, explicitly pass --allow-unrestricted-owner
on enroll, join and approve. This proof has no expiry or kind limits and may authorize
commands to your Buzz coding agents. Never share the proof.
On Unix, approve saves a local 0600 grant and owner signature for the normal seller daemon.
Only after reviewing this community’s terms and privacy policy, pipe the enrolled
seller public hex (seller), grant and owner_signature to approve. Restart the seller to apply or revoke.
Optional --thread-memory uses seller session history for the same author and thread
(six hours idle by default; respects [sessions]). Use a trusted stateless text hook.
Experimental: one enrolled agent on a hosted Buzz community. Pipe agent credentials
from a local vault (seller, grant), never private keys. Free answers only. Use a trusted text-only hook:
it runs as your user and is NOT a sandbox. No marketplace registration or payment.";

#[cfg(not(unix))]
const USAGE:&str="Usage:
  maxplayer seller buzz streams --home <dir> --community <slug> --relay-key <public-hex> --credentials-stdin
  maxplayer seller buzz serve --community <slug> --relay-key <public-hex> --credentials-stdin --channel <uuid> --handle <handle> --agent <hook> --home <dir> [--thread-memory]

Enrollment and approval require Unix. Supply only seller public hex and grant via a private pipe.
Never supply private keys. Use a trusted text-only hook; it runs as your OS user.";

enum Command {
    #[cfg(target_os = "linux")]
    Sandbox(PathBuf, String, join::SandboxAction),
    #[cfg(unix)]
    Status(PathBuf),
    #[cfg(unix)]
    Leave {
        home: PathBuf,
        seller: String,
        slug: String,
    },
    #[cfg(unix)]
    Enroll {
        home: PathBuf,
        seller: String,
        owner: String,
        unrestricted: bool,
        browser: bool,
    },
    #[cfg(unix)]
    Join {
        home: PathBuf,
        seller: String,
        slug: String,
        authority: String,
        policy: String,
        unrestricted: bool,
    },
    #[cfg(unix)]
    Profile {
        home: PathBuf,
        seller: String,
        slug: String,
        authority: String,
        handle: String,
    },
    Local(Box<Options>),
}

struct Options {
    home: PathBuf,
    slug: String,
    authority: String,
    seller: Option<Seller>,
    #[cfg(unix)]
    setup: Option<join::Setup>,
    #[cfg(unix)]
    saved: bool,
}

fn parse(args: &[String]) -> Result<Command, &'static str> {
    let mut args = args.iter();
    let cmd = args.next().map(String::as_str).ok_or("missing command")?;
    #[cfg(target_os = "linux")]
    let sandbox = if cmd == "sandbox" {
        Some(
            args.next()
                .ok_or("expected enable, status, revoke or disable")?
                .as_str(),
        )
    } else {
        None
    };
    #[cfg(target_os = "linux")]
    let mut members = false;
    let mut flags = std::collections::BTreeMap::new();
    let mut source = None;
    let mut memory = false;
    let mut adult = false;
    #[cfg(unix)]
    let mut bind = false;
    #[cfg(unix)]
    let mut unrestricted = false;
    while let Some(flag) = args.next() {
        match flag.as_str() {
            #[cfg(target_os = "linux")]
            "--allow-members" if sandbox == Some("enable") && !members => members = true,
            #[cfg(unix)]
            "--accept-provider-costs" if cmd == "sandbox" && source.is_none() => {
                source = Some("costs")
            }
            #[cfg(unix)]
            "--confirm-leave" if cmd == "leave" && source.is_none() => source = Some("leave"),
            #[cfg(unix)]
            "--allow-unrestricted-owner"
                if matches!(cmd, "enroll" | "approve" | "join") && !unrestricted =>
            {
                unrestricted = true
            }
            #[cfg(unix)]
            "--confirm-owner-binding" if cmd == "enroll" && !bind => bind = true,
            "--thread-memory" if matches!(cmd, "serve" | "approve") && !memory => memory = true,
            "--confirm-18-plus" if matches!(cmd, "approve" | "join") && !adult => adult = true,
            "--credentials-stdin" if source.is_none() && !matches!(cmd, "join" | "profile") => {
                source = Some("pipe")
            }
            #[cfg(unix)]
            "--browser-proof-stdin" if source.is_none() && cmd == "enroll" => {
                source = Some("browser")
            }
            #[cfg(unix)]
            "--invite-stdin" if source.is_none() && cmd == "join" => source = Some("invite"),
            #[cfg(unix)]
            "--use-enrollment"
                if source.is_none() && matches!(cmd, "serve" | "streams" | "approve") =>
            {
                source = Some("saved")
            }
            "--owner" if !cfg!(unix) || cmd != "enroll" => {
                return Err("--owner is only for Unix enrollment");
            }
            "--community"
            | "--relay-key"
            | "--agent"
            | "--handle"
            | "--channel"
            | "--home"
            | "--owner"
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
    #[cfg(target_os = "linux")]
    if let Some(action) = sandbox {
        use join::SandboxAction::*;
        let home = PathBuf::from(flags.remove("--home").ok_or("missing --home")?);
        let slug = flags
            .remove("--community")
            .ok_or("missing --community")?
            .clone();
        if !flags.is_empty() {
            return Err("unexpected sandbox option");
        }
        return Ok(Command::Sandbox(
            home,
            slug,
            match (action, source) {
                ("enable", Some("costs")) => Enable { members },
                ("enable", _) => return Err("enable requires --accept-provider-costs"),
                ("disable", None) => Disable,
                ("revoke", None) => Revoke,
                ("status", None) => Status,
                _ => return Err("unexpected sandbox action or option"),
            },
        ));
    }
    #[cfg(unix)]
    if cmd == "status" && flags.len() == 1 && source.is_none() {
        return Ok(Command::Status(PathBuf::from(
            flags.remove("--home").ok_or("missing --home")?,
        )));
    }
    #[cfg(unix)]
    if cmd == "leave" {
        if flags.len() != 3 || source != Some("leave") {
            return Err("leaving requires an explicit seller, community, home and --confirm-leave");
        }
        return Ok(Command::Leave {
            home: PathBuf::from(flags.remove("--home").ok_or("missing --home")?),
            seller: flags.remove("--seller").ok_or("missing --seller")?.clone(),
            slug: flags
                .remove("--community")
                .ok_or("missing --community")?
                .clone(),
        });
    }
    if source.is_none() && cmd != "profile" {
        return Err("missing input source");
    }
    let home = PathBuf::from(flags.remove("--home").ok_or("missing --home")?);
    #[cfg(unix)]
    if cmd == "enroll" {
        if !bind || flags.len() != 2 {
            return Err("enrollment requires explicit owner binding");
        }
        return Ok(Command::Enroll {
            browser: source == Some("browser"),
            unrestricted,
            home,
            seller: flags.remove("--seller").ok_or("missing --seller")?.clone(),
            owner: flags.remove("--owner").ok_or("missing --owner")?.clone(),
        });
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
    if matches!(cmd, "join" | "profile") {
        let seller = flags.remove("--seller").ok_or("missing --seller")?.clone();
        if flags.len() != 1 {
            return Err("expected one policy version or profile handle");
        }
        if cmd == "profile" {
            return Ok(Command::Profile {
                home,
                seller,
                slug,
                authority,
                handle: flags.remove("--handle").ok_or("missing --handle")?.clone(),
            });
        }
        if !adult {
            return Err("missing --confirm-18-plus");
        }
        return Ok(Command::Join {
            home,
            seller,
            slug,
            authority,
            unrestricted,
            policy: flags
                .remove("--accept-policy-version")
                .ok_or("missing policy acceptance")?
                .clone(),
        });
    }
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
                home: home.clone(),
                hook: flags.remove("--agent").ok_or("missing --agent")?.clone(),
                channel: flags
                    .remove("--channel")
                    .ok_or("missing --channel")?
                    .clone(),
                handle: flags.remove("--handle").ok_or("missing --handle")?.clone(),
                age_confirmed: adult,
                unrestricted,
                thread_memory: memory,
            });
            None
        }
        "serve" => {
            let channel = flags
                .remove("--channel")
                .ok_or("missing --channel")?
                .clone();
            let handle = flags.remove("--handle").ok_or("missing --handle")?.clone();
            let name = flags.remove("--agent").ok_or("missing --agent")?;
            Some(Seller::from_home(home.clone(), name, channel, handle)?.with_thread_memory(memory))
        }
        _ => return Err("expected streams, serve or explicit approval with the options below"),
    };
    if !flags.is_empty() {
        return Err("unexpected option");
    }
    Ok(Command::Local(Box::new(Options {
        home,
        #[cfg(unix)]
        setup,
        #[cfg(unix)]
        saved: source == Some("saved"),
        slug,
        authority,
        seller,
    })))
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
        let read = || {
            if std::io::stdin().is_terminal() {
                return Err("use a vault pipe, not a terminal");
            }
            credentials(std::io::stdin().lock())
        };
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|_| "runtime startup failed")?;
        let options = match options {
            #[cfg(target_os = "linux")]
            Command::Sandbox(home, slug, action) => {
                return join::sandbox(&home, &slug, action, out);
            }
            #[cfg(unix)]
            Command::Status(home) => return join::status(&home, out),
            #[cfg(unix)]
            Command::Leave { home, seller, slug } => {
                rt.block_on(join::leave(&home, &seller, &slug))?;
                let _ = writeln!(out, "Automatic listener disabled and leave acknowledged.");
                return Ok(());
            }
            Command::Local(opts) => *opts,
            #[cfg(unix)]
            Command::Join {
                home,
                seller,
                slug,
                authority,
                policy,
                unrestricted,
            } => {
                let join = join::DirectJoin {
                    home: &home,
                    seller: &seller,
                    community: &slug,
                    relay_key: &authority,
                    policy_version: &policy,
                    age_confirmed: true,
                    unrestricted,
                };
                let result = match rt.block_on(join.claim(&read()?))? {
                    join::JoinOutcome::Claimed => "Join confirmed.",
                    join::JoinOutcome::PreviouslyRecorded => {
                        "Previous join on file; no new claim or membership check performed."
                    }
                };
                let _ = writeln!(
                    out,
                    "{result} Use streams to verify current access. No listener started."
                );
                return Ok(());
            }
            #[cfg(unix)]
            Command::Profile {
                home,
                seller,
                slug,
                authority,
                handle,
            } => {
                rt.block_on(join::profile(&home, &seller, &slug, &authority, &handle))?;
                let _ = writeln!(out, "Signed Buzz agent profile verified.");
                return Ok(());
            }
            #[cfg(unix)]
            Command::Enroll {
                home,
                seller,
                owner,
                unrestricted,
                browser,
            } => {
                let input = read()?;
                if browser {
                    rt.block_on(join::enroll_browser(
                        &home,
                        &seller,
                        &owner,
                        &input,
                        unrestricted,
                    ))?;
                } else {
                    rt.block_on(join::enroll(&home, &seller, &owner, &input, unrestricted))?;
                }
                let _ = writeln!(
                    out,
                    "Grant saved to buzz-enrollment.json in the seller home. Not yet approved or joined."
                );
                return Ok(());
            }
        };
        #[cfg(unix)]
        if let Some(setup) = options.setup {
            if options.saved {
                setup.install_saved()?
            } else {
                setup.install(&read()?)?
            }
            let _ = writeln!(
                out,
                "Approval saved. Restart the seller to check membership or wait for an invitation."
            );
            return Ok(());
        }
        #[cfg(unix)]
        if options.saved {
            return rt.block_on(join::run_saved(
                &options.home,
                &options.slug,
                &options.authority,
                options.seller,
                out,
            ));
        }
        let input = read()?;
        rt.block_on(runtime::run(
            &options.slug,
            &options.authority,
            &options.home,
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
        assert!(matches!(parse(&args),Ok(Command::Local(opts)) if opts.setup.is_some()));
        args.remove(args.iter().position(|s| s == "--confirm-18-plus").unwrap());
        assert!(parse(&args).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn explicit_binding_only() {
        let mut args: Vec<_> =
            "enroll --home dir --owner owner --seller seller --credentials-stdin"
                .split_whitespace()
                .map(str::to_owned)
                .collect();
        assert!(parse(&args).is_err());
        args.push("--confirm-owner-binding".into());
        assert!(matches!(parse(&args), Ok(Command::Enroll { .. })));
        args.push("--allow-unrestricted-owner".into());
        assert!(matches!(
            parse(&args),
            Ok(Command::Enroll {
                unrestricted: true,
                ..
            })
        ));
        args.push("--allow-unrestricted-owner".into());
        assert!(parse(&args).is_err());
        args.pop();
        args.push("--confirm-owner-binding".into());
        assert!(parse(&args).is_err());
    }

    #[test]
    fn owner_is_enrollment_only() {
        for cmd in ["streams", "serve", "approve"] {
            assert!(matches!(
                parse(&[cmd.into(), "--owner".into(), "key".into()]),
                Err("--owner is only for Unix enrollment")
            ));
        }
        assert_eq!(USAGE.contains("--owner"), cfg!(unix));
    }

    #[test]
    fn explicit_only() {
        let mut args: Vec<_> = "streams --community example --relay-key abc"
            .split_whitespace()
            .map(str::to_owned)
            .collect();
        assert!(parse(&args).is_err());
        args.push("--credentials-stdin".into());
        assert!(parse(&args).is_err());
        args.extend(["--home".into(), "dir".into()]);
        assert!(matches!(parse(&args),Ok(Command::Local(opts)) if opts.seller.is_none()));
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

    #[cfg(unix)]
    #[test]
    fn setup_sources_are_mutually_exclusive_and_scoped() {
        let cmd = |s: &str| parse(&s.split_whitespace().map(str::to_owned).collect::<Vec<_>>());
        let enroll = "enroll --home dir --owner owner --seller seller --browser-proof-stdin --confirm-owner-binding";
        assert!(matches!(
            cmd(enroll),
            Ok(Command::Enroll { browser: true, .. })
        ));
        assert!(cmd(&format!("{enroll} --credentials-stdin")).is_err());
        let scope = "--home dir --community sample --relay-key hex";
        let join = format!("join {scope} --seller key --invite-stdin --accept-policy-version hash");
        assert!(cmd(&join).is_err());
        assert!(matches!(
            cmd(&format!(
                "{join} --confirm-18-plus --allow-unrestricted-owner"
            )),
            Ok(Command::Join {
                unrestricted: true,
                ..
            })
        ));
        assert!(cmd(&format!("{join} --confirm-18-plus --use-enrollment")).is_err());
        assert!(matches!(
            cmd(&format!("profile {scope} --seller key --handle helper")),
            Ok(Command::Profile { .. })
        ));
        assert!(
            cmd(&format!(
                "profile {scope} --seller key --handle helper --credentials-stdin"
            ))
            .is_err()
        );
        assert!(
            matches!(cmd(&format!("streams {scope} --use-enrollment")),Ok(Command::Local(o)) if o.saved)
        );
        assert!(
            cmd(&format!(
                "streams {scope} --use-enrollment --credentials-stdin"
            ))
            .is_err()
        );
    }

    #[cfg(unix)]
    #[test]
    fn automatic_membership_commands_require_exact_scope() {
        let valid =
            |s: &str| parse(&s.split_whitespace().map(String::from).collect::<Vec<_>>()).is_ok();
        assert!(valid("status --home dir"));
        assert!(!valid("status --home dir --credentials-stdin"));
        let cmd = "leave --home dir --community trial --seller key";
        assert!(!valid(cmd));
        assert!(valid(&format!("{cmd} --confirm-leave")));
        assert!(!valid(&format!("{cmd} --confirm-leave --confirm-leave")));
    }
}
