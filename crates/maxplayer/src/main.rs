mod review_cli;
mod reviewer_cli;
mod accept_cli;
// `maxplayer account link|status|marketing` — link this agent's key to an email (email signup).
mod account_cli;
// #818: the build-time commit stamp `--version` prints. Compiled on every build — provenance is not
// a feature, and a deployed binary that cannot say what it was built from is the state #818 measured.
mod build_stamp;
mod buyer;
mod cli;
mod collect_cli;
// Container-side delivery orchestrator entrypoint (`maxplayer __deliver …`, Track B). INTERNAL.
mod deliver_cli;
mod delivery_cli;
#[cfg(feature = "wallet")]
mod daemon;
mod doctor;
#[cfg(test)]
mod test_exec;
mod exec;
#[cfg(feature = "wallet")]
mod job_cli;
mod mcp;
// `maxplayer mint` (info) and `maxplayer mint install` (the released `maxplayer-mint` + <home>/mint/).
mod mint_cli;
mod profile_cli;
// `maxplayer report` (docs/specs/maxplayer-report.md): bug reports to the team, the local error ring
// and the "offer a report" hint. `wallet`, like `account`: sending signs NIP-98 with the home key,
// and a build without it has no `maxplayer report` for a hint to point at.
#[cfg(feature = "wallet")]
mod report;
// The `sell` surface is the seller advertise path: it publishes the kind-0 identity and boots the
// heartbeat loop that announces capability. `acp` compiles in the agent-execution that lets a seat
// actually deliver;
// without it a booted seller advertises a seat it can never run a job on and a buyer loses the sats
// at award (#360). Gate the whole surface on `acp` so a buyer-only build cannot advertise at all.
#[cfg(feature = "acp")]
mod sell;
// `maxplayer seller fees` — the seller-facing read-out of the platform fee journal. Same gate as
// `sell`: it is reached only through the `seller` arm and reads the seller node's store.
#[cfg(feature = "acp")]
mod seller_fees;
// `maxplayer seller drain` (#1299): signals the seller holding this home's lock. Same gate as `sell`.
#[cfg(feature = "acp")]
mod seller_drain;
// `maxplayer seller jobs`: each won job and whether it was paid. Same gate as `sell`.
#[cfg(feature = "acp")]
mod seller_jobs;
#[cfg(feature = "acp")]
mod seller_hook;
// The containment probe is compiled on every build, not only the seller one: the payload half runs
// INSIDE the launcher, and a seat may reasonably run the probe from a binary it already trusts.
#[cfg(feature = "wallet")]
mod sandbox_probe;
// The retired-seat holder reaper (#905). `acp`, not `wallet`: it calls `sandbox_netns::reap_orphans`,
// which needs the docker runner behind that feature â the same gate the boot reaper carries.
#[cfg(feature = "acp")]
mod sandbox_reap;
// `maxplayer skill` and the ONE docs-pointer constant `--help`, `doctor`, seller first-run and the
// MCP handshake all print from. Every build: a box with nothing but the binary must be able to
// find the documentation.
mod skill;
mod swarm_cli;
// `maxplayer team …` (docs/specs/maxplayer-team.md); replaces the separate team binary.
#[cfg(feature = "wallet")]
mod team_cli;
#[cfg(feature = "wallet")]
mod team_reminder;
// `maxplayer webhook …` (docs/specs/outgoing-webhooks.md): the relay pings a URL on team activity.
#[cfg(feature = "wallet")]
mod webhook_cli;
// Trade's serve hosted in the buyer daemon and the seller (`[trade] serve`).
#[cfg(feature = "wallet")]
mod trade_host;
#[cfg(feature = "stub-pay")]
mod stub_pay_cli;
// `auto_update`: the same update, installed by a running daemon or by a process a command starts.
#[cfg(feature = "wallet")]
mod auto_update;
// `maxplayer update`: this binary replaced by the latest stable release.
#[cfg(feature = "wallet")]
mod update_cli;
// The npm package's part of it: which npm install this binary belongs to, and its update.
#[cfg(feature = "wallet")]
mod npm_install;
mod wallet_cli;
mod whoami;

fn main() {
    // Token trading (crates/maxplayer-trade): lots, takes, swap recovery and its own money commands on
    // this home's key and wallet. It gets the OS arguments as they are (paths need not be UTF-8);
    // clap owns its parsing, help and exit codes. Every other command needs UTF-8 and gets a usage
    // error (exit 1) instead of the panic `std::env::args()` gives.
    let os: Vec<std::ffi::OsString> = std::env::args_os().collect();
    #[cfg(feature = "wallet")]
    if os.get(1).and_then(|a| a.to_str()) == Some("trade") {
        std::process::exit(i32::from(maxplayer_trade::cli::main_from(
            std::iter::once(std::ffi::OsString::from("maxplayer trade"))
                .chain(os[2..].iter().cloned()),
        )));
    }
    let Some(args) = os
        .into_iter()
        .map(|a| a.into_string().ok())
        .collect::<Option<Vec<String>>>()
    else {
        eprintln!("maxplayer: arguments must be valid UTF-8");
        std::process::exit(1);
    };
    let code = cli::run(args, &mut std::io::stdout(), &mut std::io::stderr());
    std::process::exit(code);
}
