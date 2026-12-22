//! maxplayer seller buzz: where this seller answers people in Buzz.
use maxplayer_core::{
    buzz::{self, Address, Store},
    home,
};
use std::io::{IsTerminal, Read, Write};
use std::path::{Path, PathBuf};

const USAGE: &str = "Usage:
  maxplayer seller buzz add <community address> [--home <dir>]
  maxplayer seller buzz remove <community address> [--home <dir>]
  maxplayer seller buzz list [--home <dir>]
  maxplayer seller buzz invites [on --accept-terms | off] [--home <dir>]
  maxplayer seller buzz enroll --owner <public-hex> --confirm-owner-binding (--browser-proof-stdin | --credentials-stdin) [--allow-unrestricted-owner] [--home <dir>]

Lets people in a Buzz community mention this seller and work with it in a thread, using its own
agent, tools, sandbox and job slots. A community admin adds the seller's public key as a member and
puts it in the streams where it should answer. Then add the community here, for example:
  maxplayer seller buzz add wss://example.communities.buzz.xyz
Changes apply to a running seller within seconds.

Everyone in those streams can use the seller. It is free for them and you pay your AI provider;
each person can send 10 messages an hour and the seller takes 50 in total. Maxplayer's safety check
reads their messages and your seller's replies. Needs [sandbox] mode = \"docker\".

invites on lets any community admin add this seller from its page on maxplayer.ai by pasting an
invite link; the seller then joins by itself. With --accept-terms you accept each community's
terms and privacy policy in advance and confirm you are 18 or older. A community you remove is not
joined again from an invite.

enroll is only for communities that ask for an owner sign-in; add says so. It permanently binds this
seller to the owner's Buzz account. Pipe in the JSON owner proof from Buzz Desktop (Security,
Authorize external identity) with --browser-proof-stdin and --allow-unrestricted-owner. That proof
has no expiry and may let its holder command your Buzz agents, so never share it. Never pipe a
private key.";

type Outcome = Result<(), String>;

struct Options {
    command: String,
    address: Option<Address>,
    home: PathBuf,
    owner: Option<String>,
    bind: bool,
    unrestricted: bool,
    browser: Option<bool>,
    invites: Option<bool>,
}

fn parse(args: &[String]) -> Result<Options, String> {
    let mut args = args.iter();
    let command = args.next().cloned().unwrap_or_default();
    let (mut address, mut home_dir, mut owner) = (None, None, None);
    let (mut bind, mut unrestricted, mut browser) = (false, false, None);
    let (mut invites, mut terms) = (None, false);
    let enroll = command == "enroll";
    if !matches!(
        command.as_str(),
        "add" | "remove" | "list" | "invites" | "enroll"
    ) {
        return Err("expected add, remove, list, invites or enroll".into());
    }
    while let Some(arg) = args.next() {
        let mut value = || {
            args.next()
                .cloned()
                .ok_or(format!("missing value for {arg}"))
        };
        match arg.as_str() {
            "--home" if home_dir.is_none() => home_dir = Some(PathBuf::from(value()?)),
            "--owner" if enroll && owner.is_none() => owner = Some(value()?),
            "--confirm-owner-binding" if enroll => bind = true,
            "--allow-unrestricted-owner" if enroll => unrestricted = true,
            "--browser-proof-stdin" if enroll && browser.is_none() => browser = Some(true),
            "--credentials-stdin" if enroll && browser.is_none() => browser = Some(false),
            "on" | "off" if command == "invites" && invites.is_none() => {
                invites = Some(arg == "on")
            }
            "--accept-terms" if command == "invites" => terms = true,
            text if matches!(command.as_str(), "add" | "remove")
                && address.is_none()
                && !text.starts_with("--") =>
            {
                address = Some(Address::parse(text)?)
            }
            _ => return Err(format!("unexpected option {arg}")),
        }
    }
    if matches!(command.as_str(), "add" | "remove") && address.is_none() {
        return Err("missing the community address".into());
    }
    if invites == Some(true) && !terms {
        return Err("invites on needs --accept-terms: the seller accepts each community's terms for you, and you confirm you are 18 or older".into());
    }
    if enroll && !(bind && owner.is_some() && browser.is_some()) {
        return Err("enroll needs --owner, --confirm-owner-binding and one input option".into());
    }
    let home = match home_dir {
        Some(dir) => dir,
        None => home::default_home_dir().map_err(|e| e.to_string())?,
    };
    if !home.join("key").is_file() {
        return Err(format!("no seller home at {}", home.display()));
    }
    Ok(Options {
        command,
        address,
        home,
        owner,
        bind,
        unrestricted,
        browser,
        invites,
    })
}

fn config(home: &Path) -> Result<home::MaxplayerConfig, String> {
    Ok(home::bootstrap(home).map_err(|e| e.to_string())?.config)
}

fn seller_key(home: &Path) -> Result<nostr_sdk::PublicKey, String> {
    let secret = home::read_key_file_hex(&home.join("key")).map_err(|e| e.to_string())?;
    let keys = nostr_sdk::Keys::parse(&secret).map_err(|_| "invalid seller key")?;
    Ok(keys.public_key())
}

/// Anyone in a community can ask for work, so it never runs on the bare host.
fn ready(home: &Path) -> Result<home::MaxplayerConfig, String> {
    let config = config(home)?;
    if config.seller.is_none() {
        return Err("this home is not set up to sell yet; run maxplayer seller serve first".into());
    }
    if !config
        .sandbox
        .as_ref()
        .is_some_and(|s| s.mode == home::SandboxMode::Docker)
    {
        return Err("anyone in the community can ask for work, so the seller needs [sandbox] mode = \"docker\" in config.toml".into());
    }
    Ok(config)
}

fn invites(options: &Options, out: &mut dyn Write) -> Outcome {
    if options.invites == Some(true) {
        ready(&options.home)?;
    }
    let store = Store::open(&options.home)?;
    if let Some(on) = options.invites {
        store.set_invites(on)?;
    }
    let _ = writeln!(
        out,
        "{}",
        if store.invites()? {
            "Invites on. Add to Buzz appears on this seller's maxplayer.ai page within about five minutes while it is running, and it joins any community it is invited to."
        } else {
            "Invites off. Add communities with maxplayer seller buzz add <address>."
        }
    );
    Ok(())
}

fn add(options: &Options, address: &Address, out: &mut dyn Write) -> Outcome {
    let config = ready(&options.home)?;
    let key = seller_key(&options.home)?;
    let name = config.profile.as_ref().and_then(|p| p.name.as_deref());
    let check = runtime()?.block_on(buzz::check(&options.home, address, name));
    if check.as_ref().err() == Some(&buzz::NO_RELAY) {
        return Err(format!("{}; nothing was added", buzz::NO_RELAY));
    }
    let new = Store::open(&options.home)?.add(address, now())?;
    let _ = writeln!(
        out,
        "{} {}.",
        if new { "Added" } else { "Already added:" },
        address.host()
    );
    match check {
        Ok(check) if check.streams == 0 => {
            let _ = writeln!(
                out,
                "Connected, but the seller is in no stream yet. Ask an admin to add it to one."
            );
        }
        Ok(check) => {
            let name = check.names.first().map_or("the seller", String::as_str);
            let _ = writeln!(
                out,
                "Connected. People can mention @{name} in {} stream(s) while the seller is running.",
                check.streams
            );
        }
        Err(reason) => {
            let _ = writeln!(
                out,
                "Not connected yet: {reason}.\nIf an admin has not added this seller, ask them to add this public key as a member and to a stream:\n  {}\nA running seller keeps trying.",
                key.to_hex()
            );
        }
    }
    let _ = writeln!(
        out,
        "Everyone in its streams can use it. It is free for them; you pay your AI provider."
    );
    Ok(())
}

fn list(options: &Options, out: &mut dyn Write) -> Outcome {
    let communities = Store::open(&options.home)?.communities()?;
    if communities.is_empty() {
        let _ = writeln!(
            out,
            "No Buzz communities. Add one with maxplayer seller buzz add <address>."
        );
    }
    for c in communities {
        let _ = writeln!(out, "{}  {} answered", c.address.url(), c.completed);
    }
    Ok(())
}

fn enroll(options: &Options, out: &mut dyn Write) -> Outcome {
    if std::io::stdin().is_terminal() {
        return Err("pipe the owner proof in; do not type it in a terminal".into());
    }
    let mut input = Vec::new();
    std::io::stdin()
        .lock()
        .take(16385)
        .read_to_end(&mut input)
        .map_err(|_| "could not read the owner proof")?;
    if input.is_empty() || input.len() > 16384 {
        return Err("empty or oversized owner proof".into());
    }
    let seller = seller_key(&options.home)?.to_hex();
    let owner = options.owner.as_deref().unwrap_or_default();
    let (home, rt) = (&options.home, runtime()?);
    if options.browser == Some(true) {
        rt.block_on(buzz::enroll_browser(
            home,
            &seller,
            owner,
            &input,
            options.unrestricted,
        ))?;
    } else {
        rt.block_on(buzz::enroll(
            home,
            &seller,
            owner,
            &input,
            options.unrestricted,
        ))?;
    }
    let _ = writeln!(
        out,
        "Owner sign-in saved. It covers every community this seller is added to."
    );
    Ok(())
}

fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

fn runtime() -> Result<tokio::runtime::Runtime, String> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| e.to_string())
}

pub fn run(args: &[String], out: &mut dyn Write, err: &mut dyn Write) -> i32 {
    if args.is_empty() || crate::cli::is_help_request(args) {
        let _ = writeln!(out, "{USAGE}");
        return 0;
    }
    let options = match parse(args) {
        Ok(options) => options,
        Err(reason) => {
            let _ = writeln!(
                err,
                "seller buzz: {reason}. See maxplayer seller buzz --help."
            );
            return 1;
        }
    };
    debug_assert!(options.command != "enroll" || options.bind);
    let result = match (options.command.as_str(), &options.address) {
        ("add", Some(address)) => add(&options, address, out),
        ("remove", Some(address)) => Store::open(&options.home)
            .and_then(|store| store.remove(address))
            .map(|found| {
                let _ = writeln!(
                    out,
                    "{}",
                    if found {
                        "Removed. A running seller stops answering there within seconds."
                    } else {
                        "That community was not added."
                    }
                );
            })
            .map_err(str::to_owned),
        ("list", _) => list(&options, out),
        ("invites", _) => invites(&options, out),
        _ => enroll(&options, out),
    };
    match result {
        Ok(()) => 0,
        Err(reason) => {
            let _ = writeln!(err, "seller buzz: {reason}");
            2
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn go(args: &[&str]) -> (i32, String, String) {
        let args: Vec<_> = args.iter().map(|s| (*s).to_owned()).collect();
        let (mut out, mut err) = (vec![], vec![]);
        let code = run(&args, &mut out, &mut err);
        (
            code,
            String::from_utf8(out).unwrap(),
            String::from_utf8(err).unwrap(),
        )
    }

    #[test]
    fn help_reaches_this_command() {
        let (mut out, mut err) = (vec![], vec![]);
        assert_eq!(
            crate::sell::run(&["buzz".into(), "--help".into()], &mut out, &mut err),
            0
        );
        assert!(String::from_utf8(out).unwrap().contains("seller buzz add"));
        assert!(err.is_empty());
    }

    #[test]
    fn add_refuses_a_seller_without_a_container_sandbox() {
        let dir = tempfile::tempdir().unwrap();
        home::bootstrap(dir.path()).unwrap();
        let root = dir.path().to_str().unwrap();
        let (code, _, err) = go(&["add", "a.example", "--home", root]);
        assert_eq!(code, 2);
        assert!(err.contains("set up to sell"), "{err}");
        assert!(
            go(&["list", "--home", root])
                .1
                .contains("No Buzz communities")
        );
        assert!(
            go(&["remove", "a.example", "--home", root])
                .1
                .contains("was not added")
        );
    }

    #[test]
    fn options_are_strict_and_enrollment_needs_explicit_binding() {
        let dir = tempfile::tempdir().unwrap();
        home::bootstrap(dir.path()).unwrap();
        let root = dir.path().to_str().unwrap();
        for bad in [
            &["add", "--home", root][..],
            &["add", "ws://a.example", "--home", root],
            &["add", "a.example", "b.example", "--home", root],
            &["list", "a.example", "--home", root],
            &["join", "--home", root],
            &[
                "enroll",
                "--owner",
                "aa",
                "--browser-proof-stdin",
                "--home",
                root,
            ],
            &["add", "a.example", "--home", "/nonexistent"],
            &["invites", "on", "--home", root],
            &["invites", "on", "off", "--home", root],
            &["add", "a.example", "--accept-terms", "--home", root],
        ] {
            assert_eq!(go(bad).0, 1, "{bad:?}");
        }
    }
}
