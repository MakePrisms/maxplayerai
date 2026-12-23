//! `maxplayer wallet` — flexible ecash wallet management (CLI).
//!
//! Never echoes the secret key. Bolt11 may appear on argv; `receive` takes its token from
//! `--token-file` or stdin (argv still accepted for compatibility). Neither is written to logs here.

use std::io::Write;
use std::path::PathBuf;

use maxplayer_core::home::{self, DEFAULT_MINIBITS_MINT_URL, DEFAULT_MINT_URL, MaxplayerHome};
#[cfg(feature = "wallet")]
use maxplayer_core::wallet_ops;

const SUCCESS: i32 = 0;
const USAGE_ERROR: i32 = 1;
const RUNTIME_ERROR: i32 = 2;
/// `wallet send --out`: the send went through but the token file could not be written; the token
/// was printed on stdout instead. Distinct from [`RUNTIME_ERROR`] ("nothing left the wallet").
#[cfg(feature = "wallet")]
const SENT_TOKEN_NOT_WRITTEN: i32 = 5;

#[derive(Debug, Default)]
struct CommonOpts {
    home: Option<PathBuf>,
    mint: Option<String>,
    amount: Option<u64>,
    /// `receive --add-mint` (#1256): add the token's mint without prompting. Receive-only, so
    /// `parse_common` never sets it; `parse_receive_args` strips the flag first.
    add_mint: bool,
}

/// The most one `wallet send` or `wallet melt` moves out of the wallet (the per-operation cap the
/// trading commands had before they moved here).
const MAX_SPEND_SATS: u64 = 100_000;

/// Default amount `maxplayer wallet setup` asks the mint for (mirrors the old setup_wallet MCP tool).
/// On the shipped default mint that is an invoice for 21 sats, not a gift.
const SETUP_FUND_SATS: u64 = 21;

/// Entry from `cli::run` for `maxplayer wallet ...`.
pub fn run(args: &[String], out: &mut dyn Write, err: &mut dyn Write) -> i32 {
    // #570: a sole `--help` at any wallet level (`wallet --help`, `wallet <sub> --help`, `wallet
    // mints <sub> --help`) prints usage to STDOUT and exits 0 here, before `parse_common` (which
    // rejects `--help` as an unknown flag) or any wallet op runs.
    if crate::cli::is_help_request(args) {
        wallet_usage(out);
        return SUCCESS;
    }
    match args.first().map(String::as_str) {
        Some("setup") => cmd_setup(&args[1..], out, err),
        Some("balance") => cmd_balance(&args[1..], out, err),
        Some("pending") => cmd_pending(&args[1..], out, err),
        Some("mint") => cmd_mint(&args[1..], out, err),
        Some("mint-complete") => cmd_mint_complete(&args[1..], out, err),
        Some("send") => cmd_send(&args[1..], out, err),
        Some("receive") => cmd_receive(&args[1..], out, err),
        Some("melt") => cmd_melt(&args[1..], out, err),
        Some("invoice") => cmd_invoice(&args[1..], out, err),
        Some("mints") => cmd_mints(&args[1..], out, err),
        Some("reconcile") => cmd_reconcile(&args[1..], out, err),
        Some("complete-locked") => cmd_complete_locked(&args[1..], out, err),
        _ => {
            wallet_usage(err);
            USAGE_ERROR
        }
    }
}

fn wallet_usage(err: &mut dyn Write) {
    let _ = writeln!(
        err,
        "Usage:\n\
         \x20 maxplayer wallet setup [<amount>] [--mint <url>] [--home <path>]   # bootstrap ~/.maxplayer, then invoice <amount> (default 21) from the mint\n\
         \x20 maxplayer wallet balance [--mint <url>] [--home <path>]\n\
         \x20 maxplayer wallet pending [--mint <url>] [--all] [--json] [--home <path>]   # read-only: sent tokens still pending here, with their state at the mint (unspent = never redeemed); --all adds redeemed ones; exits 0 when the mint does not answer (state unknown)\n\
         \x20 maxplayer wallet mint <amount> [--mint <url>] [--home <path>]\n\
         \x20 maxplayer wallet mint-complete <quote_id> [--amount <sats>] [--mint <url>] [--home <path>]\n\
         \x20 maxplayer wallet send <amount> [--out <file>] [--mint <url>] [--home <path>]   # max 100000; --out writes a new 0600 token file instead of stdout; take an unredeemed token back with `receive --token-file <file>`\n\
         \x20 maxplayer wallet receive (--token-file <path> | -) [--add-mint] [--home <path>]   # `-` reads the token from stdin (paste, then Ctrl-D); a <token> argument still works but lands in shell history\n\
         \x20\x20\x20# a token from a mint not in your wallet: --add-mint adds it and receives; on a terminal you are asked (not with `-`)\n\
         \x20 maxplayer wallet melt <bolt11> [--max-debit <sats>] [--mint <url>] [--home <path>]   # --max-debit: refuse before spending if invoice + the mint's fee reserve exceeds it\n\
         \x20 maxplayer wallet invoice <amount> [--mint <url>] [--home <path>]\n\
         \x20 maxplayer wallet mints list [--home <path>]\n\
         \x20 maxplayer wallet mints add <url> [--home <path>]\n\
         \x20 maxplayer wallet mints remove <url> [--force] [--home <path>]   # refused while the mint holds a balance; --force keeps the balance in the wallet, unspent by jobs until re-added\n\
         \x20 maxplayer wallet reconcile [--home <path>]   # retire eligible incomplete send sagas (no receipt/credit)\n\
         \x20 maxplayer wallet complete-locked --job-id <id> --result-id <id> --delivery-integrity-hash <hex> --job-hash <hex> --seller-pubkey <hex> --amount <sats> --seller-signature <hex> [--creq-hash <hex>] [--accepted-mint <url> ...] [--realized-mint <url>] [--home <path>]\n\
         \x20\x20\x20# operator: complete ONE payment wedged at Locked by proof-gated REUSE of the already-minted token (never re-mints; STOPS + alarms if the token reads spent)\n"
    );
    // The mint line interpolates the shipped default constant rather than restating it, so this help
    // can never drift from the mint the code actually ships — a hardcoded name once let it keep
    // naming "testnut" after the default had already moved (#378, #447).
    let _ = writeln!(
        err,
        "Default mint is {DEFAULT_MINIBITS_MINT_URL}. `setup` and `mint` print a Lightning invoice \
         you pay to fund the wallet; nothing is auto-funded. Use `--mint <url>` to fund from a \
         different mint, or `mints add <url>` to configure one.\n\
         Exit codes: 0 success, 1 usage error, 2 runtime error"
    );
}

fn bootstrap_home(opts: &CommonOpts, err: &mut dyn Write) -> Result<MaxplayerHome, i32> {
    let root = match opts.home.clone() {
        Some(path) => path,
        None => home::default_home_dir().map_err(|error| {
            let _ = writeln!(err, "{error}");
            RUNTIME_ERROR
        })?,
    };
    home::bootstrap(&root).map_err(|error| {
        let _ = writeln!(err, "{error}");
        RUNTIME_ERROR
    })
}

fn parse_common(args: &[String]) -> Result<(CommonOpts, Vec<String>), String> {
    let mut opts = CommonOpts::default();
    let mut positional = Vec::new();
    let mut index = 0;
    while index < args.len() {
        match args[index].as_str() {
            "--home" => {
                index += 1;
                let value = args
                    .get(index)
                    .ok_or_else(|| "--home requires a path".to_owned())?;
                opts.home = Some(PathBuf::from(value));
            }
            "--mint" => {
                index += 1;
                let value = args
                    .get(index)
                    .ok_or_else(|| "--mint requires a url".to_owned())?;
                opts.mint = Some(value.clone());
            }
            "--amount" => {
                index += 1;
                let value = args
                    .get(index)
                    .ok_or_else(|| "--amount requires a value".to_owned())?;
                opts.amount = Some(parse_amount(value)?);
            }
            flag if flag.starts_with("--") => {
                return Err(format!("unknown flag: {flag}"));
            }
            other => positional.push(other.to_owned()),
        }
        index += 1;
    }
    Ok((opts, positional))
}

fn parse_amount(raw: &str) -> Result<u64, String> {
    raw.parse::<u64>()
        .map_err(|_| format!("invalid amount: {raw}"))
        .and_then(|amount| {
            if amount == 0 {
                Err("amount must be > 0".into())
            } else {
                Ok(amount)
            }
        })
}

/// Remove `flag <value>` (given at most once) from `args`, for a flag only one subcommand takes.
#[cfg_attr(not(feature = "wallet"), allow(dead_code))]
fn take_value_flag(args: &[String], flag: &str) -> Result<(Option<String>, Vec<String>), String> {
    let mut value = None;
    let mut rest = Vec::with_capacity(args.len());
    let mut index = 0;
    while index < args.len() {
        if args[index] == flag {
            index += 1;
            let given = args
                .get(index)
                .filter(|value| !value.starts_with("--"))
                .ok_or_else(|| format!("{flag} requires a value"))?;
            if value.replace(given.clone()).is_some() {
                return Err(format!("{flag} given more than once"));
            }
        } else {
            rest.push(args[index].clone());
        }
        index += 1;
    }
    Ok((value, rest))
}

#[cfg(not(feature = "wallet"))]
fn cmd_balance(_args: &[String], _out: &mut dyn Write, err: &mut dyn Write) -> i32 {
    let _ = writeln!(err, "maxplayer wallet requires the wallet feature");
    USAGE_ERROR
}
#[cfg(not(feature = "wallet"))]
fn cmd_pending(_args: &[String], _out: &mut dyn Write, err: &mut dyn Write) -> i32 {
    cmd_balance(_args, _out, err)
}
#[cfg(not(feature = "wallet"))]
fn cmd_setup(_args: &[String], _out: &mut dyn Write, err: &mut dyn Write) -> i32 {
    cmd_balance(_args, _out, err)
}
#[cfg(not(feature = "wallet"))]
fn cmd_reconcile(_args: &[String], _out: &mut dyn Write, err: &mut dyn Write) -> i32 {
    cmd_balance(_args, _out, err)
}
#[cfg(not(feature = "wallet"))]
fn cmd_mint(_args: &[String], _out: &mut dyn Write, err: &mut dyn Write) -> i32 {
    cmd_balance(_args, _out, err)
}
#[cfg(not(feature = "wallet"))]
fn cmd_mint_complete(_args: &[String], _out: &mut dyn Write, err: &mut dyn Write) -> i32 {
    cmd_balance(_args, _out, err)
}
#[cfg(not(feature = "wallet"))]
fn cmd_send(_args: &[String], _out: &mut dyn Write, err: &mut dyn Write) -> i32 {
    cmd_balance(_args, _out, err)
}
#[cfg(not(feature = "wallet"))]
fn cmd_receive(_args: &[String], _out: &mut dyn Write, err: &mut dyn Write) -> i32 {
    cmd_balance(_args, _out, err)
}
#[cfg(not(feature = "wallet"))]
fn cmd_melt(_args: &[String], _out: &mut dyn Write, err: &mut dyn Write) -> i32 {
    cmd_balance(_args, _out, err)
}
#[cfg(not(feature = "wallet"))]
fn cmd_invoice(_args: &[String], _out: &mut dyn Write, err: &mut dyn Write) -> i32 {
    cmd_balance(_args, _out, err)
}
#[cfg(not(feature = "wallet"))]
fn cmd_mints(_args: &[String], _out: &mut dyn Write, err: &mut dyn Write) -> i32 {
    cmd_balance(_args, _out, err)
}
#[cfg(not(feature = "wallet"))]
fn cmd_complete_locked(_args: &[String], _out: &mut dyn Write, err: &mut dyn Write) -> i32 {
    cmd_balance(_args, _out, err)
}

#[cfg(feature = "wallet")]
fn cmd_balance(args: &[String], out: &mut dyn Write, err: &mut dyn Write) -> i32 {
    let (opts, positional) = match parse_common(args) {
        Ok(value) => value,
        Err(message) => {
            let _ = writeln!(err, "{message}");
            wallet_usage(err);
            return USAGE_ERROR;
        }
    };
    if !positional.is_empty() {
        wallet_usage(err);
        return USAGE_ERROR;
    }
    let home = match bootstrap_home(&opts, err) {
        Ok(home) => home,
        Err(code) => return code,
    };
    let rows = match wallet_ops::balances_blocking(&home) {
        Ok(rows) => rows,
        Err(error) => {
            let _ = writeln!(err, "{error}");
            return RUNTIME_ERROR;
        }
    };
    let filter = match opts.mint.as_deref() {
        Some(raw) => match wallet_ops::normalize_mint_url(raw) {
            Ok(url) => Some(url),
            Err(error) => {
                let _ = writeln!(err, "{error}");
                return RUNTIME_ERROR;
            }
        },
        None => None,
    };
    // #679: both totals accumulate INSIDE the loop, i.e. AFTER the `--mint` filter, so every printed
    // total sums exactly the rows printed above it. #668 hoisted them out of the loop and made them
    // whole-wallet, which under `--mint <X>` reported sats held at mints the filter excluded and that
    // appear nowhere in the output — a total no line in the output adds up to. Unfiltered output is
    // unchanged: with no filter every row is matched, so both sums are the whole-wallet figures.
    let mut matched = 0u64;
    let mut total = 0u64;
    let mut configured_total = 0u64;
    for row in &rows {
        if let Some(filter) = filter.as_deref() {
            if row.mint_url != filter {
                continue;
            }
        }
        matched = matched.saturating_add(1);
        total = total.saturating_add(row.balance_sats);
        if row.configured {
            configured_total = configured_total.saturating_add(row.balance_sats);
        }
        let _ = writeln!(out, "{}", balance_row_line(row));
    }
    if filter.is_some() && matched == 0 {
        let _ = writeln!(
            err,
            "no proofs for mint={} (queried wallet db and configured mints; check 'maxplayer wallet mints list')",
            filter.as_deref().unwrap_or("")
        );
        return RUNTIME_ERROR;
    }
    if configured_total != total {
        let _ = writeln!(out, "configured_total_sats={configured_total}");
    }
    let _ = writeln!(out, "total_sats={total}");
    write_held_sagas(&home, filter.as_deref(), out, err);
    SUCCESS
}

/// `wallet pending` (#1486): READ-ONLY. Every sent token whose proofs are still `PENDING_SPENT` in
/// this wallet, with its state at the mint (NUT-07). Unredeemed (`unspent`) tokens are listed by
/// default; `--all` adds the redeemed (`spent`) ones. Exits 0 whatever the mint answers: a proof the
/// mint did not answer reads `unknown`. Exit 2 only when the local wallet cannot be read.
#[cfg(feature = "wallet")]
fn cmd_pending(args: &[String], out: &mut dyn Write, err: &mut dyn Write) -> i32 {
    // `--json`/`--all` are this command's own switches; a value flag keeps its next argument, so
    // `--home --json <dir>` stays a usage error instead of losing the switch.
    let mut json = false;
    let mut all = false;
    let mut rest = Vec::with_capacity(args.len());
    let mut index = 0;
    while index < args.len() {
        match args[index].as_str() {
            "--json" => json = true,
            "--all" => all = true,
            flag @ ("--home" | "--mint" | "--amount") => {
                rest.push(flag.to_owned());
                if let Some(value) = args.get(index + 1).filter(|value| !value.starts_with("--")) {
                    rest.push(value.clone());
                    index += 1;
                } else {
                    let _ = writeln!(err, "{flag} requires a value");
                    wallet_usage(err);
                    return USAGE_ERROR;
                }
            }
            _ => rest.push(args[index].clone()),
        }
        index += 1;
    }
    let (opts, positional) = match parse_common(&rest) {
        Ok(value) => value,
        Err(message) => {
            let _ = writeln!(err, "{message}");
            wallet_usage(err);
            return USAGE_ERROR;
        }
    };
    if !positional.is_empty() || opts.amount.is_some() {
        wallet_usage(err);
        return USAGE_ERROR;
    }
    let filter = match opts.mint.as_deref().map(wallet_ops::normalize_mint_url) {
        Some(Ok(url)) => Some(url),
        Some(Err(error)) => {
            let _ = writeln!(err, "{error}");
            return USAGE_ERROR;
        }
        None => None,
    };
    let root = match opts.home.clone() {
        Some(path) => path,
        None => match home::default_home_dir() {
            Ok(path) => path,
            Err(error) => {
                let _ = writeln!(err, "{error}");
                return RUNTIME_ERROR;
            }
        },
    };
    // Read-only: no home bootstrap (it may create or rewrite files). The wallet database is read
    // in place, read-only; a home or wallet that does not exist has sent nothing.
    let report = match maxplayer_core::wallet_pending::pending_blocking(
        &root.join("wallet"),
        filter.as_deref(),
    ) {
        Ok(report) => report,
        Err(error) => {
            let _ = writeln!(err, "{error}");
            return RUNTIME_ERROR;
        }
    };
    if json {
        let _ = writeln!(out, "{}", report.to_json(all));
    } else {
        write_pending(&report, all, out);
    }
    SUCCESS
}

/// The readable `wallet pending` listing: one `mint=` line per mint, one `token` line per listed
/// token, then what was left out and why some states are unknown.
#[cfg(feature = "wallet")]
fn write_pending(
    report: &maxplayer_core::wallet_pending::PendingReport,
    all: bool,
    out: &mut dyn Write,
) {
    use maxplayer_core::wallet_pending::MintState;
    if report.tokens.is_empty() {
        let _ = writeln!(out, "no sent tokens are pending in this wallet");
        return;
    }
    for mint in &report.mints {
        let mut line = format!(
            "mint={} tokens={} proofs={} amount_sats={} spent_sats={} unspent_sats={} pending_sats={} unknown_sats={}",
            mint.mint_url,
            mint.tokens,
            mint.proofs,
            mint.amount_sats,
            mint.sats.spent,
            mint.sats.unspent,
            mint.sats.pending,
            mint.sats.unknown,
        );
        if let Some(error) = &mint.error {
            line.push_str(&format!(" error={error:?}"));
        }
        let _ = writeln!(out, "{line}");
    }
    let mut hidden = 0usize;
    for token in &report.tokens {
        if !all && token.mint_state == MintState::Spent {
            hidden += 1;
            continue;
        }
        let _ = writeln!(
            out,
            "token mint={} sent_at={} amount_sats={} proofs={} mint_state={} attempt={} tx={}",
            token.mint_url,
            token.sent_at.as_deref().unwrap_or("-"),
            token.amount_sats,
            token.proofs,
            token.mint_state.as_str(),
            token.attempt_id.as_deref().unwrap_or("-"),
            token.transaction_id.as_deref().unwrap_or("-"),
        );
    }
    if hidden > 0 {
        let _ = writeln!(
            out,
            "spent_tokens_hidden={hidden} (redeemed by the payee; --all lists them)"
        );
    }
    if report.mints.iter().any(|mint| !mint.checked) {
        let _ = writeln!(
            out,
            "unknown = the mint gave no answer for those proofs (see error=); run again later"
        );
    }
}

/// Review r3 L2: the sagas the last wallet pass kept (as `reconcile` reports them), so a held swap's
/// missing outputs and a held send's reserved inputs are explained where the balance is read. Only
/// when there are any (the common output keeps its exact grammar); count on stdout, one remediation
/// line per saga on stderr. A failed read is reported and does not change the exit code.
#[cfg(feature = "wallet")]
fn write_held_sagas(
    home: &maxplayer_core::home::MaxplayerHome,
    mint_filter: Option<&str>,
    out: &mut dyn Write,
    err: &mut dyn Write,
) {
    let held = match wallet_ops::held_sagas_blocking(home) {
        Ok(held) => held,
        Err(error) => {
            let _ = writeln!(err, "held sagas: could not read ({error})");
            return;
        }
    };
    let held: Vec<_> = held
        .into_iter()
        .filter(|held| {
            mint_filter.is_none_or(|filter| {
                wallet_ops::normalize_mint_url(&held.mint_url)
                    .ok()
                    .as_deref()
                    == Some(filter)
            })
        })
        .collect();
    if held.is_empty() {
        return;
    }
    // Same counters as `wallet reconcile`: swaps whose outputs are not all back, then sends/melts
    // kept while their swap is resolved.
    for (label, swaps) in [("swap_held", true), ("send_held", false)] {
        let ids: Vec<&str> = held
            .iter()
            .filter(|held| (held.kind == "swap") == swaps)
            .map(|held| held.saga_id.as_str())
            .collect();
        if !ids.is_empty() {
            let _ = writeln!(out, "{label}={} saga_ids={}", ids.len(), ids.join(","));
        }
    }
    for held in &held {
        let _ = writeln!(err, "{}", held.remediation());
    }
}

#[cfg(feature = "wallet")]
fn cmd_setup(args: &[String], out: &mut dyn Write, err: &mut dyn Write) -> i32 {
    let (opts, positional) = match parse_common(args) {
        Ok(value) => value,
        Err(message) => {
            let _ = writeln!(err, "{message}");
            wallet_usage(err);
            return USAGE_ERROR;
        }
    };
    let amount = match positional.as_slice() {
        [] => SETUP_FUND_SATS,
        [raw] => match parse_amount(raw) {
            Ok(amount) => amount,
            Err(message) => {
                let _ = writeln!(err, "{message}");
                return USAGE_ERROR;
            }
        },
        _ => {
            wallet_usage(err);
            return USAGE_ERROR;
        }
    };
    // Bootstrap ~/.maxplayer (config + autogen key + wallet dir), then fund. `home::bootstrap` never
    // prints the secret key.
    let mut home = match bootstrap_home(&opts, err) {
        Ok(home) => home,
        Err(code) => return code,
    };
    // #445 (Option 1, fail-closed): never SILENTLY auto-fund play money from invisible home state.
    // If setup resolves to the testnut play mint without the user naming it via `--mint`, refuse and
    // force the money-type decision into the open — a money act must be affirmed, not defaulted.
    if let Some(reason) = refuse_silent_play_money(opts.mint.as_deref(), home.config.default_mint())
    {
        let _ = writeln!(err, "{reason}");
        return RUNTIME_ERROR;
    }
    // #506-C: make the advertised one-command form work on a fresh home — `wallet setup --mint <url>`
    // auto-adds an unconfigured mint (identical to `wallet mints add <url>`) instead of exiting 2
    // ("not configured"). Idempotent, and never changes the default (adds to extra_mints only).
    if let Some(raw) = opts.mint.as_deref() {
        match wallet_ops::add_mint(&mut home, raw) {
            Ok(normalized) => {
                // Keep stdout available for the payment invoice.
                if let Some(hint) = seller_mint_hint(&home, &normalized) {
                    let _ = writeln!(err, "{hint}");
                }
            }
            Err(error) => {
                let _ = writeln!(err, "{error}");
                return RUNTIME_ERROR;
            }
        }
    }
    match wallet_ops::mint_blocking(&home, amount, opts.mint.as_deref()) {
        Ok(wallet_ops::MintFlow::Funded(outcome)) => {
            let _ = writeln!(out, "{}", setup_funded_summary(&home.root, &outcome));
            SUCCESS
        }
        Ok(wallet_ops::MintFlow::NeedsPayment(quote)) => {
            // The ordinary path on the shipped default: a real mint invoices, and the sats are the
            // user's. Only a dev test mint settles its own invoice and lands in `Funded` above.
            let _ = writeln!(err, "{}", setup_needs_payment_summary(&quote));
            let _ = writeln!(out, "{}", quote.invoice);
            SUCCESS
        }
        Err(error) => {
            let _ = writeln!(err, "{error}");
            RUNTIME_ERROR
        }
    }
}

/// #445 (Option 1): decide whether `wallet setup` must REFUSE rather than silently auto-fund play
/// money. Returns `Some(reason)` to refuse — exactly when the mint would resolve to the testnut play
/// mint AND the user did not name a mint via `--mint`, so play money would be funded from invisible
/// home state. A mint named explicitly (real OR testnut) is an affirmation and always proceeds. Pure
/// so every branch is unit-tested without a live mint.
#[cfg(feature = "wallet")]
fn refuse_silent_play_money(explicit_mint: Option<&str>, default_mint: &str) -> Option<String> {
    if explicit_mint.is_some() {
        return None;
    }
    if wallet_ops::MoneyType::of_mint(default_mint) != wallet_ops::MoneyType::Play {
        return None;
    }
    Some(format!(
        "refusing to auto-fund PLAY money: this home's default mint is the testnut dev/play mint \
         ({DEFAULT_MINT_URL}), which silently self-funds fake sats. To fund play money, affirm it \
         explicitly with `--mint {DEFAULT_MINT_URL}`; for real money, `maxplayer wallet mints add \
         <real-mint>` (or set a real default). Nothing was funded."
    ))
}

/// A loud marker for play (testnut dev) money, empty for every ordinary mint. The testnut dev mint
/// self-mints fake sats; surfacing that keeps a dev home from mistaking play money for real funds.
/// Ordinary mints carry no class label — a mint is a mint, identified by its URL (#577). Returns a
/// leading-space field so callers append it directly; empty means the field is simply absent.
#[cfg(feature = "wallet")]
fn play_money_marker(mint_url: &str) -> &'static str {
    match wallet_ops::MoneyType::of_mint(mint_url) {
        wallet_ops::MoneyType::Play => " play_money=true",
        wallet_ops::MoneyType::Real => "",
    }
}

/// Summary line for a `wallet setup` that FUNDED. Only the testnut dev mint auto-pays its own invoice,
/// so this row is play money in practice and carries the play-money marker; an ordinary mint would
/// carry none (#577).
#[cfg(feature = "wallet")]
fn setup_funded_summary(home_root: &std::path::Path, outcome: &wallet_ops::MintOutcome) -> String {
    format!(
        "status=funded home={} funded_sats={} balance_sats={} mint={}{}",
        home_root.display(),
        outcome.funded_sats,
        outcome.balance_sats,
        outcome.mint_url,
        play_money_marker(&outcome.mint_url),
    )
}

/// Summary line for a `wallet setup` that returned an invoice to pay (the ordinary path: the mint
/// invoices and the sats are the user's). A play-money marker appears only for a dev play mint;
/// ordinary mints carry no class label (#577).
#[cfg(feature = "wallet")]
fn setup_needs_payment_summary(quote: &wallet_ops::MintQuote) -> String {
    format!(
        "status=needs_payment amount_sats={} mint={}{} quote_id={} (pay the invoice below, then `maxplayer wallet mint-complete {}`)",
        quote.amount_sats,
        quote.mint_url,
        play_money_marker(&quote.mint_url),
        quote.quote_id,
        quote.quote_id,
    )
}

/// One `wallet balance` row: mint URL, role, balance. A play-money marker trails the row only for a
/// dev play mint; ordinary mints carry no class label — the URL is the mint's identity (#577).
/// `mint_name="…"` follows the URL only when the mint named itself (self-chosen, like a seller's kind-0
/// name; `display_mint_name` keeps it from forging another field), so unnamed rows keep the old grammar.
#[cfg(feature = "wallet")]
fn balance_row_line(row: &wallet_ops::MintBalance) -> String {
    // `reserved_sats` only when something is held, so the common line keeps its exact grammar.
    let reserved = if row.reserved_sats > 0 {
        format!(" reserved_sats={}", row.reserved_sats)
    } else {
        String::new()
    };
    let name = row
        .name
        .as_deref()
        .and_then(|name| maxplayer_core::mint_wire::display_mint_name(Some(name)))
        .map(|name| format!(" mint_name=\"{name}\""))
        .unwrap_or_default();
    format!(
        "mint={}{name} role={} balance_sats={}{reserved}{}",
        row.mint_url,
        if !row.configured {
            "unconfigured"
        } else if row.is_default {
            "default"
        } else {
            "extra"
        },
        row.balance_sats,
        play_money_marker(&row.mint_url),
    )
}

/// One `wallet mints list` row: like [`balance_row_line`] without a balance (list never reads one).
#[cfg(feature = "wallet")]
fn mints_list_row_line(row: &wallet_ops::MintBalance) -> String {
    format!(
        "mint={} role={}{}",
        row.mint_url,
        if row.is_default { "default" } else { "extra" },
        play_money_marker(&row.mint_url),
    )
}

#[cfg(feature = "wallet")]
fn cmd_reconcile(args: &[String], out: &mut dyn Write, err: &mut dyn Write) -> i32 {
    use maxplayer_core::{buyer_fund, payment_wallet};

    let (opts, positional) = match parse_common(args) {
        Ok(value) => value,
        Err(message) => {
            let _ = writeln!(err, "{message}");
            wallet_usage(err);
            return USAGE_ERROR;
        }
    };
    if !positional.is_empty() {
        wallet_usage(err);
        return USAGE_ERROR;
    }
    let home = match bootstrap_home(&opts, err) {
        Ok(home) => home,
        Err(code) => return code,
    };
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            let _ = writeln!(err, "reconcile runtime: {error}");
            return RUNTIME_ERROR;
        }
    };
    let report = runtime.block_on(async {
        let wallet = buyer_fund::open_wallet_async(&home)
            .await
            .map_err(|error| error.to_string())?;
        payment_wallet::retire_eligible_incomplete_sagas_in(&wallet, Some(&home.wallet_dir))
            .await
            .map_err(|error| error.to_string())
    });
    match report {
        Ok(report) => {
            let _ = writeln!(
                out,
                "retired={} mapped_token_created={} swap_rolled_back={} swap_recovered={} swap_held={}",
                report.retired,
                report.mapped_token_created,
                report.swap_rolled_back,
                report.swap_recovered,
                report.swap_held.len()
            );
            if !report.send_held.is_empty() {
                let _ = writeln!(out, "send_held={}", report.send_held.len());
            }
            for held in report.swap_held.iter().chain(&report.send_held) {
                let _ = writeln!(err, "{}", held.remediation());
            }
            SUCCESS
        }
        Err(error) => {
            let _ = writeln!(err, "{error}");
            // Review r4 L4: a refused pass still recorded what it keeps and why; show it here too.
            write_held_sagas(&home, None, out, err);
            RUNTIME_ERROR
        }
    }
}

/// Distinct exit code for the STOP+alarm path: the recovered token read spent at the mint. Kept
/// apart from the ordinary runtime-error code so a monitoring wrapper can page a human on the
/// accounting gap specifically.
#[cfg(feature = "wallet")]
const COMPLETE_LOCKED_SPENT_ALARM: i32 = 3;

/// `maxplayer wallet complete-locked` — operator-invoked completion of ONE payment wedged at a
/// recovered `Locked`. Proof-gates the already-minted P2PK-locked token at the mint and, only if
/// every proof is Unspent, REUSES it (never re-mints). A spent token STOPS and emits a loud ALARM.
#[cfg(feature = "wallet")]
fn cmd_complete_locked(args: &[String], out: &mut dyn Write, err: &mut dyn Write) -> i32 {
    use maxplayer_core::authorize_pay::complete_recovered_locked_async;
    use maxplayer_core::budget::BudgetGate;

    let (home_path, request) = match parse_complete_locked(args) {
        Ok(value) => value,
        Err(message) => {
            let _ = writeln!(err, "{message}");
            complete_locked_usage(err);
            return USAGE_ERROR;
        }
    };
    let opts = CommonOpts {
        home: home_path,
        ..CommonOpts::default()
    };
    let home = match bootstrap_home(&opts, err) {
        Ok(home) => home,
        Err(code) => return code,
    };
    let mut gate = match BudgetGate::from_home(&home) {
        Ok(gate) => gate,
        Err(error) => {
            let _ = writeln!(err, "{error}");
            return RUNTIME_ERROR;
        }
    };
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            let _ = writeln!(err, "complete-locked runtime: {error}");
            return RUNTIME_ERROR;
        }
    };
    let result = runtime.block_on(complete_recovered_locked_async(&home, &mut gate, request));
    report_complete_locked(result, out, err)
}

/// Map the completion outcome to operator output + exit code. Pure (no I/O beyond the writers) so
/// the STOP+alarm behavior is unit-testable without a live wallet.
#[cfg(feature = "wallet")]
fn report_complete_locked(
    result: Result<
        maxplayer_core::authorize_pay::CompleteLockedOutcome,
        maxplayer_core::authorize_pay::AuthorizePayError,
    >,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    use maxplayer_core::authorize_pay::AuthorizePayError;
    use maxplayer_core::payment::PaymentError;
    match result {
        Ok(outcome) => {
            let _ = writeln!(
                out,
                "complete-locked ok state={} attempt_id={} amount_sats={} spent_total_sats={}",
                payment_state_label(&outcome.state),
                outcome.attempt_id,
                outcome.amount_sats,
                outcome.spent_total_sats,
            );
            SUCCESS
        }
        // STOP + ALARM: the recovered token's proofs read spent — the P2PK-locked proofs can only be
        // spent by the seller, so the seller was ALREADY paid by some path we did not record. Loud,
        // greppable, DISTINCT exit so a monitor can page a human. The core entrypoint left the
        // journal untouched (it never advanced), so there is no partial state to unwind.
        Err(AuthorizePayError::Payment(PaymentError::LockedTokenSpent(detail))) => {
            let _ = writeln!(
                err,
                "ALARM complete-locked spent-token: {detail}. NOT resending. VERIFY whether our own \
                 prior (interrupted) send delivered — a spent proof during interrupt-recovery is \
                 benign — versus an unaccounted redemption; escalate the accounting gap only if \
                 unexplained. Journal left unchanged."
            );
            COMPLETE_LOCKED_SPENT_ALARM
        }
        // STOP (not the accounting-gap alarm): no token reconciled for this attempt — refuse rather
        // than blind-remint a token we cannot account for.
        Err(AuthorizePayError::Payment(PaymentError::LockedTokenMissing(detail))) => {
            let _ = writeln!(
                err,
                "complete-locked refused: {detail}. No token reconciled for this attempt — refusing \
                 to remint. Journal left unchanged."
            );
            RUNTIME_ERROR
        }
        Err(error) => {
            let _ = writeln!(err, "complete-locked: {error}");
            RUNTIME_ERROR
        }
    }
}

/// Human label for a folded payment state (no field echo).
#[cfg(feature = "wallet")]
fn payment_state_label(state: &maxplayer_core::payment::PaymentState) -> &'static str {
    use maxplayer_core::payment::PaymentState;
    match state {
        PaymentState::Intent { .. } => "Intent",
        PaymentState::Locked { .. } => "Locked",
        PaymentState::Sent { .. } => "Sent",
        PaymentState::ReceiptPublished { .. } => "ReceiptPublished",
        PaymentState::Closed { .. } => "Closed",
    }
}

/// Fetch the value that must follow a flag at `args[index]`.
#[cfg(feature = "wallet")]
fn require_value<'a>(args: &'a [String], index: usize, flag: &str) -> Result<&'a str, String> {
    args.get(index)
        .map(String::as_str)
        .ok_or_else(|| format!("{flag} requires a value"))
}

/// Unwrap a required flag, naming it in the error.
#[cfg(feature = "wallet")]
fn required(value: Option<String>, flag: &str) -> Result<String, String> {
    value.ok_or_else(|| format!("{flag} is required"))
}

/// Parse `complete-locked` flags into `(home, request)`. All identity flags are required so the
/// SAME attempt id (and journal) as the original pay is targeted; `--creq-hash`, `--accepted-mint`
/// (repeatable), and `--realized-mint` are optional and mirror the accept-bind.
#[cfg(feature = "wallet")]
fn parse_complete_locked(
    args: &[String],
) -> Result<
    (
        Option<PathBuf>,
        maxplayer_core::authorize_pay::CompleteLockedRequest,
    ),
    String,
> {
    use maxplayer_core::authorize_pay::CompleteLockedRequest;

    let mut home: Option<PathBuf> = None;
    let mut job_id: Option<String> = None;
    let mut result_id: Option<String> = None;
    let mut delivery_integrity_hash: Option<String> = None;
    let mut job_hash: Option<String> = None;
    let mut seller_pubkey: Option<String> = None;
    let mut amount_sats: Option<u64> = None;
    let mut seller_signature: Option<String> = None;
    let mut creq_hash: Option<String> = None;
    let mut realized_mint: Option<String> = None;
    let mut accepted_mints: Vec<String> = Vec::new();

    let mut index = 0;
    while index < args.len() {
        match args[index].as_str() {
            "--home" => {
                index += 1;
                home = Some(PathBuf::from(require_value(args, index, "--home")?));
            }
            "--job-id" => {
                index += 1;
                job_id = Some(require_value(args, index, "--job-id")?.to_owned());
            }
            "--result-id" => {
                index += 1;
                result_id = Some(require_value(args, index, "--result-id")?.to_owned());
            }
            "--delivery-integrity-hash" => {
                index += 1;
                delivery_integrity_hash =
                    Some(require_value(args, index, "--delivery-integrity-hash")?.to_owned());
            }
            "--job-hash" => {
                index += 1;
                job_hash = Some(require_value(args, index, "--job-hash")?.to_owned());
            }
            "--seller-pubkey" => {
                index += 1;
                seller_pubkey = Some(require_value(args, index, "--seller-pubkey")?.to_owned());
            }
            "--amount" => {
                index += 1;
                amount_sats = Some(parse_amount(require_value(args, index, "--amount")?)?);
            }
            "--seller-signature" => {
                index += 1;
                seller_signature =
                    Some(require_value(args, index, "--seller-signature")?.to_owned());
            }
            "--creq-hash" => {
                index += 1;
                creq_hash = Some(require_value(args, index, "--creq-hash")?.to_owned());
            }
            "--realized-mint" => {
                index += 1;
                realized_mint = Some(require_value(args, index, "--realized-mint")?.to_owned());
            }
            "--accepted-mint" => {
                index += 1;
                accepted_mints.push(require_value(args, index, "--accepted-mint")?.to_owned());
            }
            flag if flag.starts_with("--") => return Err(format!("unknown flag: {flag}")),
            other => return Err(format!("unexpected positional argument: {other}")),
        }
        index += 1;
    }

    let request = CompleteLockedRequest {
        job_id: required(job_id, "--job-id")?,
        result_id: required(result_id, "--result-id")?,
        delivery_integrity_hash: required(delivery_integrity_hash, "--delivery-integrity-hash")?,
        job_hash: required(job_hash, "--job-hash")?,
        seller_pubkey: required(seller_pubkey, "--seller-pubkey")?,
        amount_sats: amount_sats.ok_or_else(|| "--amount is required".to_owned())?,
        seller_signature: required(seller_signature, "--seller-signature")?,
        creq_hash,
        accepted_mints,
        realized_mint,
    };
    Ok((home, request))
}

#[cfg(feature = "wallet")]
fn complete_locked_usage(err: &mut dyn Write) {
    let _ = writeln!(
        err,
        "Usage:\n  maxplayer wallet complete-locked --job-id <id> --result-id <id> \
         --delivery-integrity-hash <hex> --job-hash <hex> --seller-pubkey <hex> --amount <sats> \
         --seller-signature <hex> [--creq-hash <hex>] [--accepted-mint <url> ...] \
         [--realized-mint <url>] [--home <path>]\n\n\
         Completes ONE payment wedged at Locked by proof-gated REUSE of the already-minted token \
         (never re-mints). If the token reads spent at the mint it STOPS, emits an ALARM, and \
         leaves the journal unchanged.\n\
         Exit codes: 0 success, 1 usage error, 2 runtime error, 3 SPENT alarm (accounting gap)"
    );
}

#[cfg(feature = "wallet")]
fn cmd_mint(args: &[String], out: &mut dyn Write, err: &mut dyn Write) -> i32 {
    let (opts, positional) = match parse_common(args) {
        Ok(value) => value,
        Err(message) => {
            let _ = writeln!(err, "{message}");
            wallet_usage(err);
            return USAGE_ERROR;
        }
    };
    let amount = match positional.as_slice() {
        [raw] => match parse_amount(raw) {
            Ok(amount) => amount,
            Err(message) => {
                let _ = writeln!(err, "{message}");
                return USAGE_ERROR;
            }
        },
        _ => {
            wallet_usage(err);
            return USAGE_ERROR;
        }
    };
    let home = match bootstrap_home(&opts, err) {
        Ok(home) => home,
        Err(code) => return code,
    };
    // #445 (Option 1, fail-closed): `wallet mint` tops up via the same auto-funding mint_blocking
    // path as `setup`, so a SILENT testnut auto-fund is refused identically — a money act is affirmed
    // with `--mint`, never defaulted from invisible home state. Same predicate, same placement.
    if let Some(reason) = refuse_silent_play_money(opts.mint.as_deref(), home.config.default_mint())
    {
        let _ = writeln!(err, "{reason}");
        return RUNTIME_ERROR;
    }
    match wallet_ops::mint_blocking(&home, amount, opts.mint.as_deref()) {
        Ok(wallet_ops::MintFlow::Funded(outcome)) => {
            let _ = writeln!(
                out,
                "minted_sats={} balance_sats={} mint={} quote_id={}",
                outcome.funded_sats, outcome.balance_sats, outcome.mint_url, outcome.quote_id
            );
            SUCCESS
        }
        Ok(wallet_ops::MintFlow::NeedsPayment(quote)) => {
            // Bolt11 before any poll — payer must fund, then complete_mint.
            let _ = writeln!(
                err,
                "status=needs_payment amount_sats={} mint={} quote_id={} (pay the invoice below, then `maxplayer wallet mint-complete {}`)",
                quote.amount_sats, quote.mint_url, quote.quote_id, quote.quote_id
            );
            let _ = writeln!(out, "{}", quote.invoice);
            SUCCESS
        }
        Err(error) => {
            let _ = writeln!(err, "{error}");
            RUNTIME_ERROR
        }
    }
}

#[cfg(feature = "wallet")]
fn cmd_mint_complete(args: &[String], out: &mut dyn Write, err: &mut dyn Write) -> i32 {
    let (opts, positional) = match parse_common(args) {
        Ok(value) => value,
        Err(message) => {
            let _ = writeln!(err, "{message}");
            wallet_usage(err);
            return USAGE_ERROR;
        }
    };
    let quote_id = match positional.as_slice() {
        [quote_id] => quote_id.as_str(),
        _ => {
            wallet_usage(err);
            return USAGE_ERROR;
        }
    };
    let home = match bootstrap_home(&opts, err) {
        Ok(home) => home,
        Err(code) => return code,
    };
    match wallet_ops::complete_mint_by_id_blocking(
        &home,
        quote_id,
        opts.amount,
        opts.mint.as_deref(),
    ) {
        Ok(outcome) => {
            let _ = writeln!(
                out,
                "funded_sats={} balance_sats={} mint={} quote_id={}",
                outcome.funded_sats, outcome.balance_sats, outcome.mint_url, outcome.quote_id
            );
            SUCCESS
        }
        Err(error) => {
            let _ = writeln!(err, "{error}");
            RUNTIME_ERROR
        }
    }
}

#[cfg(feature = "wallet")]
fn cmd_send(args: &[String], out: &mut dyn Write, err: &mut dyn Write) -> i32 {
    // `--out` is send-only, so it is split out before `parse_common` (which refuses it).
    let (out_file, rest) = match take_value_flag(args, "--out") {
        Ok(value) => value,
        Err(message) => {
            let _ = writeln!(err, "{message}");
            return USAGE_ERROR;
        }
    };
    let out_file = out_file.map(PathBuf::from);
    let (opts, positional) = match parse_common(&rest) {
        Ok(value) => value,
        Err(message) => {
            let _ = writeln!(err, "{message}");
            wallet_usage(err);
            return USAGE_ERROR;
        }
    };
    let amount = match positional.as_slice() {
        [raw] => match parse_amount(raw) {
            Ok(amount) => amount,
            Err(message) => {
                let _ = writeln!(err, "{message}");
                return USAGE_ERROR;
            }
        },
        _ => {
            wallet_usage(err);
            return USAGE_ERROR;
        }
    };
    if amount > MAX_SPEND_SATS {
        let _ = writeln!(
            err,
            "send refused: {amount} sats is over the {MAX_SPEND_SATS}-sat limit per send"
        );
        return USAGE_ERROR;
    }
    // The --out file is created (new, 0600) BEFORE anything is sent: a taken, unwritable or
    // missing path is refused while the money is still in the wallet, and the file is never
    // overwritten. It is removed again if nothing is sent.
    let mut reserved = match &out_file {
        Some(path) => match reserve_token_file(path) {
            Ok(file) => Some(file),
            Err(error) => {
                let _ = writeln!(
                    err,
                    "--out {}: {}; nothing was sent (choose a new file in a writable directory)",
                    path.display(),
                    if error.kind() == std::io::ErrorKind::AlreadyExists {
                        "already exists".to_string()
                    } else {
                        error.to_string()
                    }
                );
                return USAGE_ERROR;
            }
        },
        None => None,
    };
    let unreserve = |path: &Option<PathBuf>| {
        if let Some(path) = path {
            let _ = std::fs::remove_file(path);
        }
    };
    let home = match bootstrap_home(&opts, err) {
        Ok(home) => home,
        Err(code) => {
            unreserve(&out_file);
            return code;
        }
    };
    match wallet_ops::send_blocking(&home, amount, opts.mint.as_deref()) {
        Ok(outcome) => {
            // Summary on stderr; the token alone on stdout for piping, or in the --out file.
            let _ = writeln!(
                err,
                "sent_sats={} balance_sats={} mint={}",
                outcome.sent_sats, outcome.balance_sats, outcome.mint_url
            );
            let (Some(path), Some(file)) = (out_file, reserved.take()) else {
                let _ = writeln!(out, "{}", outcome.token);
                return SUCCESS;
            };
            match write_token_file(file, &path, &outcome.token) {
                Ok(()) => {
                    let _ = writeln!(
                        err,
                        "token written to {} (0600); to take it back unredeemed: maxplayer wallet \
                         receive --token-file {}",
                        path.display(),
                        path.display()
                    );
                    SUCCESS
                }
                Err(error) => {
                    // The value has already left the balance: the token must not be lost. A
                    // partial file is removed so it is never mistaken for the token.
                    let _ = std::fs::remove_file(&path);
                    let printed = writeln!(out, "{}", outcome.token).and_then(|()| out.flush());
                    let _ = writeln!(
                        err,
                        "SENT but could not write --out {} ({error}); {}",
                        path.display(),
                        if printed.is_ok() {
                            "the token is on stdout instead: keep it private"
                        } else {
                            "and stdout failed too: the token was not output"
                        }
                    );
                    SENT_TOKEN_NOT_WRITTEN
                }
            }
        }
        Err(error) => {
            unreserve(&out_file);
            let _ = writeln!(err, "{error}");
            RUNTIME_ERROR
        }
    }
}

#[cfg(feature = "wallet")]
/// Create `path` empty (0600, never an existing file or a symlink), before the send.
fn reserve_token_file(path: &std::path::Path) -> std::io::Result<std::fs::File> {
    use std::os::unix::fs::OpenOptionsExt;
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
}

#[cfg(feature = "wallet")]
/// Write `token` and a newline through the file [`reserve_token_file`] created, then sync it and
/// its directory.
fn write_token_file(
    mut file: std::fs::File,
    path: &std::path::Path,
    token: &str,
) -> std::io::Result<()> {
    file.write_all(token.as_bytes())?;
    file.write_all(b"\n")?;
    file.sync_all()?;
    let dir = match path.parent() {
        Some(dir) if !dir.as_os_str().is_empty() => dir,
        _ => std::path::Path::new("."),
    };
    std::fs::File::open(dir)?.sync_all()
}

#[cfg(feature = "wallet")]
fn cmd_receive(args: &[String], out: &mut dyn Write, err: &mut dyn Write) -> i32 {
    use std::io::IsTerminal;
    let stdin = std::io::stdin();
    let stdin_is_tty = stdin.is_terminal();
    cmd_receive_with_stdin(args, &mut stdin.lock(), stdin_is_tty, out, err)
}

#[cfg(feature = "wallet")]
/// Where `wallet receive` reads its token from. The positional argv form stays for compatibility,
/// but argv lands in shell history and the process list, so `--token-file` and stdin are preferred.
#[derive(Debug, PartialEq, Eq)]
enum TokenSource {
    Argv(String),
    File(PathBuf),
    Stdin,
}

#[cfg(feature = "wallet")]
/// Split `--token-file <path>` out of the receive args (it is receive-only, so `parse_common` does
/// not know it), then pick exactly one token source. Never echoes token material in an error.
fn parse_receive_args(args: &[String]) -> Result<(CommonOpts, TokenSource), String> {
    let mut token_file: Option<PathBuf> = None;
    let mut add_mint = false;
    let mut rest = Vec::with_capacity(args.len());
    let mut index = 0;
    while index < args.len() {
        if args[index] == "--add-mint" {
            add_mint = true;
        } else if args[index] == "--token-file" {
            index += 1;
            let value = args
                .get(index)
                .ok_or_else(|| "--token-file requires a path".to_owned())?;
            if token_file.replace(PathBuf::from(value)).is_some() {
                return Err("--token-file given more than once".into());
            }
        } else {
            rest.push(args[index].clone());
        }
        index += 1;
    }
    let (mut opts, positional) = parse_common(&rest)?;
    opts.add_mint = add_mint;
    let source = match (positional.as_slice(), token_file) {
        ([], Some(path)) => TokenSource::File(path),
        // Never read stdin implicitly: a caller that forgot the token while holding an open,
        // never-closed stdin pipe would block forever. Stdin is read only for an explicit `-`.
        ([], None) => {
            return Err(
                "no token given: pass --token-file <path>, or `-` to read the token from stdin"
                    .into(),
            );
        }
        ([dash], None) if dash == "-" => TokenSource::Stdin,
        ([raw], None) => TokenSource::Argv(raw.clone()),
        ([_], Some(_)) => {
            return Err(
                "give the token either as an argument or with --token-file, not both".into(),
            );
        }
        (_, _) => return Err("receive takes at most one token".into()),
    };
    Ok((opts, source))
}

#[cfg(feature = "wallet")]
/// Upper bound on a token read from `--token-file` or stdin. A cashuB token with hundreds of
/// proofs is tens of KB; anything larger is not a token (a log file, `/dev/zero`).
const MAX_TOKEN_BYTES: u64 = 1024 * 1024;

#[cfg(feature = "wallet")]
/// Read at most [`MAX_TOKEN_BYTES`] as UTF-8. Errors name `what` (path / stdin), never content.
fn read_capped(reader: &mut dyn std::io::Read, what: &str) -> Result<String, String> {
    use std::io::Read as _;
    let mut bytes = Vec::new();
    reader
        .take(MAX_TOKEN_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| format!("cannot read {what}: {}", error.kind()))?;
    if bytes.len() as u64 > MAX_TOKEN_BYTES {
        return Err(format!(
            "{what} is larger than {} bytes; that is not a cashu token",
            MAX_TOKEN_BYTES
        ));
    }
    String::from_utf8(bytes).map_err(|_| format!("{what} is not UTF-8 text"))
}

#[cfg(feature = "wallet")]
/// Resolve the token text and trim surrounding whitespace. Errors name the source (path / stdin),
/// never the token. Stdin is read only for an explicit `-`; on a terminal a paste hint goes to
/// `err` first.
fn read_receive_token(
    source: &TokenSource,
    stdin: &mut dyn std::io::Read,
    stdin_is_tty: bool,
    err: &mut dyn Write,
) -> Result<String, String> {
    let raw = match source {
        TokenSource::Argv(raw) => raw.clone(),
        TokenSource::File(path) => {
            let what = format!("--token-file {}", path.display());
            // Refuse FIFOs, devices and directories before opening: a FIFO with no writer would
            // block and `/dev/zero` never ends.
            let metadata = std::fs::metadata(path)
                .map_err(|error| format!("cannot read {what}: {}", error.kind()))?;
            if !metadata.is_file() {
                return Err(format!("{what} is not a regular file"));
            }
            let mut file = std::fs::File::open(path)
                .map_err(|error| format!("cannot read {what}: {}", error.kind()))?;
            read_capped(&mut file, &what)?
        }
        TokenSource::Stdin => {
            if stdin_is_tty {
                let _ = writeln!(err, "paste the token, then press Ctrl-D");
            }
            read_capped(stdin, "token on stdin")?
        }
    };
    let token = raw.trim();
    if token.is_empty() {
        return Err(match source {
            TokenSource::File(path) => format!("--token-file {} is empty", path.display()),
            TokenSource::Stdin => "token on stdin is empty".into(),
            TokenSource::Argv(_) => "token is empty".into(),
        });
    }
    Ok(token.to_owned())
}

#[cfg(feature = "wallet")]
/// Defence in depth: whatever the wallet layer reports, token material never reaches stderr. The
/// exact token goes first, then [`redact_secret_runs`] catches prefixes and decoded parts.
fn redact_token(message: &str, token: &str) -> String {
    let message = if token.is_empty() {
        message.to_owned()
    } else {
        message.replace(token, "<redacted token>")
    };
    redact_secret_runs(&message)
}

#[cfg(feature = "wallet")]
/// Does a `cashuA`/`cashuB` prefix (any case) start at byte `at`?
fn token_prefix_at(bytes: &[u8], at: usize) -> bool {
    bytes.len() - at >= 6
        && (bytes[at..at + 6].eq_ignore_ascii_case(b"cashua")
            || bytes[at..at + 6].eq_ignore_ascii_case(b"cashub"))
}

#[cfg(feature = "wallet")]
/// Redact `cashuA`/`cashuB` runs (any case; base64, base64url and `%`-encoded bodies) and hex runs
/// of 32+ characters (secrets, preimages, proof `C` points, signatures), mirroring
/// `maxplayer_trade::redact_reason`. Short hex (keyset ids, codes), mint URLs and npubs stay
/// readable.
fn redact_secret_runs(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    while i < bytes.len() {
        if token_prefix_at(bytes, i) {
            let mut k = i + 6;
            while k < bytes.len()
                && (bytes[k].is_ascii_alphanumeric()
                    || matches!(bytes[k], b'-' | b'_' | b'=' | b'+' | b'/' | b'%'))
            {
                k += 1;
            }
            out.push_str("<redacted token>");
            i = k;
            continue;
        }
        if bytes[i].is_ascii_hexdigit() {
            let mut k = i;
            while k < bytes.len() && bytes[k].is_ascii_hexdigit() && !token_prefix_at(bytes, k) {
                k += 1;
            }
            if k - i >= 32 {
                out.push_str("<redacted hex>");
            } else {
                out.push_str(&text[i..k]);
            }
            i = k;
            continue;
        }
        // `i` is always on a char boundary: runs end on ASCII bytes.
        let ch = text[i..].chars().next().expect("index within text");
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

#[cfg(feature = "wallet")]
/// The wallet call behind `receive`, injectable so tests can return a token-echoing error.
type ReceiveFn<'a> = &'a dyn Fn(&MaxplayerHome, &str) -> Result<wallet_ops::ReceiveOutcome, String>;

#[cfg(feature = "wallet")]
/// Reads the token's mint without redeeming (`wallet_ops::receive_token_mint`: real-mint fence, then
/// membership). Injectable so tests that feed a fake token can still reach [`ReceiveFn`].
type TokenMintFn<'a> =
    &'a dyn Fn(&MaxplayerHome, &str) -> Result<wallet_ops::TokenMint, wallet_ops::WalletOpsError>;

#[cfg(feature = "wallet")]
/// The longest answer line the add-mint prompt reads; anything longer is not a yes.
const MAX_ANSWER_BYTES: usize = 64;

#[cfg(feature = "wallet")]
/// Ask on `err` whether to add `mint_url`, and read one answer line from `stdin` (#1256). Only
/// `y`/`yes` (any case, surrounding whitespace ignored) is a yes; an empty line, EOF, a read
/// error or an over-long line is a no.
fn confirm_add_mint(mint_url: &str, stdin: &mut dyn std::io::Read, err: &mut dyn Write) -> bool {
    let _ = write!(
        err,
        "Mint {mint_url} is not in your wallet. Add it and receive? [y/N] "
    );
    let _ = err.flush();
    let mut line = Vec::new();
    let mut byte = [0u8; 1];
    loop {
        match stdin.read(&mut byte) {
            Ok(0) => break,
            Ok(_) if byte[0] == b'\n' => break,
            Ok(_) => {
                if line.len() == MAX_ANSWER_BYTES {
                    return false;
                }
                line.push(byte[0]);
            }
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => return false,
        }
    }
    let answer = String::from_utf8_lossy(&line).trim().to_ascii_lowercase();
    matches!(answer.as_str(), "y" | "yes")
}

#[cfg(feature = "wallet")]
fn cmd_receive_with_stdin(
    args: &[String],
    stdin: &mut dyn std::io::Read,
    stdin_is_tty: bool,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    cmd_receive_with(
        args,
        stdin,
        stdin_is_tty,
        out,
        err,
        &wallet_ops::receive_token_mint,
        &|home, token| wallet_ops::receive_blocking(home, token).map_err(|error| error.to_string()),
    )
}

#[cfg(feature = "wallet")]
fn cmd_receive_with(
    args: &[String],
    stdin: &mut dyn std::io::Read,
    stdin_is_tty: bool,
    out: &mut dyn Write,
    err: &mut dyn Write,
    token_mint: TokenMintFn<'_>,
    receive: ReceiveFn<'_>,
) -> i32 {
    let (opts, source) = match parse_receive_args(args) {
        Ok(value) => value,
        Err(message) => {
            let _ = writeln!(err, "{message}");
            wallet_usage(err);
            return USAGE_ERROR;
        }
    };
    let token = match read_receive_token(&source, stdin, stdin_is_tty, err) {
        Ok(token) => token,
        Err(message) => {
            let _ = writeln!(err, "{message}");
            return USAGE_ERROR;
        }
    };
    let mut home = match bootstrap_home(&opts, err) {
        Ok(home) => home,
        Err(code) => return code,
    };
    // #1256: read the token's mint before redeeming. The real-mint fence runs inside
    // `token_mint`, so a mint it refuses ends here: never prompted for, never written to config.
    let mint = match token_mint(&home, &token) {
        Ok(mint) => mint,
        Err(error) => {
            let _ = writeln!(err, "{}", redact_token(&error.to_string(), &token));
            return RUNTIME_ERROR;
        }
    };
    let mut added = None;
    if !mint.configured {
        // Ask only on a terminal, and never when the token came from stdin (`-`): stdin is then
        // the token, not the user's answer.
        let add = opts.add_mint
            || (stdin_is_tty
                && source != TokenSource::Stdin
                && confirm_add_mint(&mint.mint_url, stdin, err));
        if !add {
            let refusal = wallet_ops::WalletOpsError::ReceiveMintNotConfigured {
                mint_url: mint.mint_url,
                default_mint: home.config.default_mint().to_string(),
            };
            let _ = writeln!(err, "{refusal}");
            return RUNTIME_ERROR;
        }
        match wallet_ops::add_mint(&mut home, &mint.mint_url) {
            Ok(normalized) => {
                // stderr, so stdout stays the one `received_sats=…` line scripts parse.
                let _ = writeln!(err, "added mint={normalized}");
                if let Some(hint) = seller_mint_hint(&home, &normalized) {
                    let _ = writeln!(err, "{hint}");
                }
                added = Some(normalized);
            }
            Err(error) => {
                let _ = writeln!(err, "{error}");
                return RUNTIME_ERROR;
            }
        }
    }
    match receive(&home, &token) {
        Ok(outcome) => {
            let _ = writeln!(
                out,
                "received_sats={} balance_sats={} mint={}",
                outcome.received_sats, outcome.balance_sats, outcome.mint_url
            );
            SUCCESS
        }
        Err(error) => {
            let _ = writeln!(err, "{}", redact_token(&error, &token));
            // The add is kept on purpose: it is cheap and harmless, and a retry then needs no flag.
            if let Some(mint_url) = added {
                let _ = writeln!(
                    err,
                    "note: mint {mint_url} was added to your wallet and stays configured \
                     (`maxplayer wallet mints remove {mint_url}` undoes it)"
                );
            }
            RUNTIME_ERROR
        }
    }
}

#[cfg(feature = "wallet")]
fn cmd_melt(args: &[String], out: &mut dyn Write, err: &mut dyn Write) -> i32 {
    // `--max-debit` is melt-only, so it is split out before `parse_common` (which refuses it).
    let (max_debit, rest) = match take_value_flag(args, "--max-debit") {
        Ok(value) => value,
        Err(message) => {
            let _ = writeln!(err, "{message}");
            return USAGE_ERROR;
        }
    };
    let max_debit = match max_debit.as_deref().map(parse_amount).transpose() {
        Ok(value) => value,
        Err(message) => {
            let _ = writeln!(err, "--max-debit: {message}");
            return USAGE_ERROR;
        }
    };
    let (opts, positional) = match parse_common(&rest) {
        Ok(value) => value,
        Err(message) => {
            let _ = writeln!(err, "{message}");
            wallet_usage(err);
            return USAGE_ERROR;
        }
    };
    let bolt11 = match positional.as_slice() {
        [raw] => raw.as_str(),
        _ => {
            wallet_usage(err);
            return USAGE_ERROR;
        }
    };
    // The per-operation cap fails closed: an invoice whose amount cannot be read (undecodable,
    // amountless) is refused, and a sub-sat amount counts rounded up.
    match wallet_ops::invoice_amount_msat(bolt11) {
        Ok(msat) if msat.div_ceil(1000) <= MAX_SPEND_SATS => {}
        Ok(msat) => {
            let _ = writeln!(
                err,
                "melt refused: {} sats is over the {MAX_SPEND_SATS}-sat limit per melt",
                msat.div_ceil(1000)
            );
            return USAGE_ERROR;
        }
        Err(error) => {
            let _ = writeln!(err, "melt refused: {error}");
            return USAGE_ERROR;
        }
    }
    // The ceiling needs the invoice's exact amount; an undecodable or amountless invoice is refused
    // before any home is created or any mint is asked.
    let ceiling = match max_debit {
        Some(max_debit_sats) => match wallet_ops::invoice_amount_sats(bolt11) {
            Ok(invoice_sats) => Some(wallet_ops::MeltCeiling {
                max_debit_sats,
                invoice_sats,
                planned_quote_id: None,
            }),
            Err(error) => {
                let _ = writeln!(err, "{error}");
                return USAGE_ERROR;
            }
        },
        None => None,
    };
    let home = match bootstrap_home(&opts, err) {
        Ok(home) => home,
        Err(code) => return code,
    };
    match wallet_ops::melt_within_blocking(&home, bolt11, opts.mint.as_deref(), ceiling.as_ref()) {
        Ok(outcome) => {
            let _ = writeln!(
                out,
                "paid_sats={} fee_sats={} balance_sats={} mint={}",
                outcome.paid_sats, outcome.fee_sats, outcome.balance_sats, outcome.mint_url
            );
            SUCCESS
        }
        Err(error) => {
            let _ = writeln!(err, "{error}");
            RUNTIME_ERROR
        }
    }
}

#[cfg(feature = "wallet")]
fn cmd_invoice(args: &[String], out: &mut dyn Write, err: &mut dyn Write) -> i32 {
    let (opts, positional) = match parse_common(args) {
        Ok(value) => value,
        Err(message) => {
            let _ = writeln!(err, "{message}");
            wallet_usage(err);
            return USAGE_ERROR;
        }
    };
    let amount = match positional.as_slice() {
        [raw] => match parse_amount(raw) {
            Ok(amount) => amount,
            Err(message) => {
                let _ = writeln!(err, "{message}");
                return USAGE_ERROR;
            }
        },
        _ => {
            wallet_usage(err);
            return USAGE_ERROR;
        }
    };
    let home = match bootstrap_home(&opts, err) {
        Ok(home) => home,
        Err(code) => return code,
    };
    // #445 (Option 1, fail-closed): `wallet invoice` auto-funds via invoice_blocking (the testnut
    // dev mint self-settles), so a SILENT testnut auto-fund is refused identically to `setup`/`mint` —
    // the money-type decision is forced open with `--mint`, never defaulted. Same predicate, same placement.
    if let Some(reason) = refuse_silent_play_money(opts.mint.as_deref(), home.config.default_mint())
    {
        let _ = writeln!(err, "{reason}");
        return RUNTIME_ERROR;
    }
    match wallet_ops::invoice_blocking(&home, amount, opts.mint.as_deref()) {
        Ok(wallet_ops::MintFlow::Funded(outcome)) => {
            let _ = writeln!(
                err,
                "status=funded funded_sats={} balance_sats={} mint={} quote_id={}",
                outcome.funded_sats, outcome.balance_sats, outcome.mint_url, outcome.quote_id
            );
            let _ = writeln!(out, "{}", outcome.invoice);
            SUCCESS
        }
        Ok(wallet_ops::MintFlow::NeedsPayment(quote)) => {
            let _ = writeln!(
                err,
                "status=needs_payment amount_sats={} mint={} quote_id={}",
                quote.amount_sats, quote.mint_url, quote.quote_id
            );
            let _ = writeln!(out, "{}", quote.invoice);
            SUCCESS
        }
        Err(error) => {
            let _ = writeln!(err, "{error}");
            RUNTIME_ERROR
        }
    }
}

#[cfg(feature = "wallet")]
fn cmd_mints(args: &[String], out: &mut dyn Write, err: &mut dyn Write) -> i32 {
    let Some(sub) = args.first().map(String::as_str) else {
        wallet_usage(err);
        return USAGE_ERROR;
    };
    // `--force` is `mints remove`-only; strip it there so `parse_common` refuses it elsewhere.
    let mut force = false;
    let rest: Vec<String> = args[1..]
        .iter()
        .filter(|arg| {
            let is_force = sub == "remove" && arg.as_str() == "--force";
            force |= is_force;
            !is_force
        })
        .cloned()
        .collect();
    let (opts, positional) = match parse_common(&rest) {
        Ok(value) => value,
        Err(message) => {
            let _ = writeln!(err, "{message}");
            wallet_usage(err);
            return USAGE_ERROR;
        }
    };
    let mut home = match bootstrap_home(&opts, err) {
        Ok(home) => home,
        Err(code) => return code,
    };
    match sub {
        "list" => {
            if !positional.is_empty() {
                wallet_usage(err);
                return USAGE_ERROR;
            }
            match wallet_ops::list_mints(&home) {
                Ok(rows) => {
                    for row in rows {
                        let _ = writeln!(out, "{}", mints_list_row_line(&row));
                    }
                    SUCCESS
                }
                Err(error) => {
                    let _ = writeln!(err, "{error}");
                    RUNTIME_ERROR
                }
            }
        }
        "add" => {
            let url = match positional.as_slice() {
                [raw] => raw.as_str(),
                _ => {
                    wallet_usage(err);
                    return USAGE_ERROR;
                }
            };
            match wallet_ops::add_mint(&mut home, url) {
                Ok(normalized) => {
                    let _ = writeln!(out, "added mint={normalized}");
                    if let Some(hint) = seller_mint_hint(&home, &normalized) {
                        let _ = writeln!(out, "{hint}");
                    }
                    // Re-adding a mint the wallet already uses refreshes the name `balance` shows.
                    // Best effort: the add itself already succeeded.
                    match wallet_ops::refresh_mint_name(&home, &normalized) {
                        Ok(Some(name)) => {
                            let _ = writeln!(out, "mint_name=\"{name}\"");
                        }
                        Ok(None) => {}
                        Err(error) => {
                            let _ =
                                writeln!(err, "note: could not refresh the mint's name: {error}");
                        }
                    }
                    SUCCESS
                }
                Err(error) => {
                    let _ = writeln!(err, "{error}");
                    RUNTIME_ERROR
                }
            }
        }
        "remove" => {
            let url = match positional.as_slice() {
                [raw] => raw.as_str(),
                _ => {
                    wallet_usage(err);
                    return USAGE_ERROR;
                }
            };
            match wallet_ops::remove_mint(&mut home, url, force) {
                Ok(removed) => {
                    let _ = writeln!(out, "removed mint={url}");
                    let stays = wallet_ops::REMOVED_BALANCE_STAYS;
                    match removed {
                        wallet_ops::RemovedBalance::Empty => {}
                        wallet_ops::RemovedBalance::Kept(holdings) => {
                            let _ = writeln!(
                                err,
                                "note: {} sats at this mint: the {stays} (`maxplayer wallet mints add {url}`)",
                                holdings.total_sats()
                            );
                        }
                        wallet_ops::RemovedBalance::Unknown(error) => {
                            let _ = writeln!(
                                err,
                                "note: the balance at this mint could not be read ({error}); any {stays} \
                                 (`maxplayer wallet mints add {url}`)"
                            );
                        }
                    }
                    SUCCESS
                }
                Err(error) => {
                    let _ = writeln!(err, "{error}");
                    RUNTIME_ERROR
                }
            }
        }
        _ => {
            wallet_usage(err);
            USAGE_ERROR
        }
    }
}

/// Wallet mint registration does not change the seller's claim payment methods.
#[cfg(feature = "wallet")]
fn seller_mint_hint(home: &MaxplayerHome, normalized: &str) -> Option<String> {
    if home.config.seller.is_none()
        || home
            .config
            .accepted_mints
            .iter()
            .any(|mint| wallet_ops::normalize_mint_url(mint).ok().as_deref() == Some(normalized))
    {
        return None;
    }
    Some(format!(
        "note: this home is a seller; to accept payment at this mint in claims, also append it to accepted_mints in {} and restart the seller node",
        home.root.join("config.toml").display()
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn take_value_flag_splits_one_flag_and_refuses_a_repeat() {
        let args: Vec<String> = ["5", "--out", "t", "--mint", "m"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        let (value, rest) = take_value_flag(&args, "--out").unwrap();
        assert_eq!(value.as_deref(), Some("t"));
        assert_eq!(rest, ["5", "--mint", "m"]);
        let twice: Vec<String> = ["--out", "a", "--out", "b"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        assert!(
            take_value_flag(&twice, "--out")
                .unwrap_err()
                .contains("more than once")
        );
        let bare: Vec<String> = vec!["--out".into()];
        assert!(
            take_value_flag(&bare, "--out")
                .unwrap_err()
                .contains("requires a value")
        );
    }

    /// `wallet send --out`: a taken path and an over-cap amount are refused before any home is
    /// created or any mint is asked; the token file is never overwritten.
    #[cfg(feature = "wallet")]
    #[test]
    fn send_out_and_cap_refuse_before_anything_is_created() {
        let dir = std::env::temp_dir().join(format!("wallet-send-out-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let taken = dir.join("taken");
        std::fs::write(&taken, "keep").unwrap();
        let home = dir.join("home");
        let run = |args: &[&str]| {
            let args: Vec<String> = args.iter().map(|s| s.to_string()).collect();
            let (mut out, mut err) = (Vec::new(), Vec::new());
            let code = cmd_send(&args, &mut out, &mut err);
            (code, String::from_utf8(err).unwrap())
        };
        let (code, err) = run(&[
            "5",
            "--out",
            taken.to_str().unwrap(),
            "--home",
            home.to_str().unwrap(),
        ]);
        assert_eq!(code, USAGE_ERROR, "{err}");
        assert!(err.contains("already exists; nothing was sent"), "{err}");
        assert_eq!(std::fs::read_to_string(&taken).unwrap(), "keep");
        // A missing directory is refused before sending (review r1 H2), not after.
        let missing = dir.join("no-such-dir").join("t");
        let (code, err) = run(&[
            "5",
            "--out",
            missing.to_str().unwrap(),
            "--home",
            home.to_str().unwrap(),
        ]);
        assert_eq!(code, USAGE_ERROR, "{err}");
        assert!(err.contains("nothing was sent"), "{err}");
        // A flag is never taken as the --out value.
        let (code, err) = run(&["5", "--out", "--home", home.to_str().unwrap()]);
        assert_eq!(code, USAGE_ERROR, "{err}");
        assert!(err.contains("requires a value"), "{err}");
        let (code, err) = run(&["100001", "--home", home.to_str().unwrap()]);
        assert_eq!(code, USAGE_ERROR, "{err}");
        assert!(err.contains("100000-sat limit"), "{err}");
        assert!(!home.exists(), "SAFETY: a refused send created the home");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(feature = "wallet")]
    #[test]
    fn write_token_file_is_new_and_private() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("wallet-token-file-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("t");
        let file = reserve_token_file(&path).unwrap();
        write_token_file(file, &path, "cashuBx").unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "cashuBx\n");
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        assert!(reserve_token_file(&path).is_err(), "never overwritten");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "cashuBx\n");
        // A dangling symlink is not followed.
        let link = dir.join("link");
        std::os::unix::fs::symlink(dir.join("target"), &link).unwrap();
        assert!(reserve_token_file(&link).is_err(), "symlink not followed");
        assert!(!dir.join("target").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The 100,000-sat melt cap fails closed (review r1 M1): an invoice over it by a fraction of a
    /// sat, and an amountless or undecodable one, are refused before any home is created.
    #[cfg(feature = "wallet")]
    #[test]
    fn melt_cap_counts_sub_sat_amounts_and_refuses_unreadable_invoices() {
        let invoice = |msat: Option<u64>| {
            use cdk::lightning_invoice::{Currency, InvoiceBuilder, PaymentSecret};
            use cdk::secp256k1::hashes::{Hash as _, sha256};
            use cdk::secp256k1::{Secp256k1, SecretKey};
            let key = SecretKey::from_slice(&[7u8; 32]).unwrap();
            let builder = InvoiceBuilder::new(Currency::Bitcoin)
                .description(String::new())
                .payment_hash(sha256::Hash::hash(&[1u8]))
                .payment_secret(PaymentSecret([42u8; 32]))
                .current_timestamp()
                .min_final_cltv_expiry_delta(144);
            match msat {
                Some(msat) => builder
                    .amount_milli_satoshis(msat)
                    .build_signed(|h| Secp256k1::new().sign_ecdsa_recoverable(h, &key))
                    .unwrap()
                    .to_string(),
                None => builder
                    .build_signed(|h| Secp256k1::new().sign_ecdsa_recoverable(h, &key))
                    .unwrap()
                    .to_string(),
            }
        };
        let dir = std::env::temp_dir().join(format!("wallet-melt-cap-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let home = dir.join("home");
        for (bolt11, needle) in [
            (invoice(Some(100_000_001)), "100001 sats is over"),
            (invoice(None), "no amount"),
            ("lnbc1bogus".to_string(), "invalid bolt11"),
        ] {
            let args = vec![bolt11, "--home".into(), home.to_str().unwrap().into()];
            let (mut out, mut err) = (Vec::new(), Vec::new());
            let code = cmd_melt(&args, &mut out, &mut err);
            let err = String::from_utf8_lossy(&err);
            assert_eq!(code, USAGE_ERROR, "{err}");
            assert!(err.contains(needle), "{needle}: {err}");
            assert!(!home.exists(), "SAFETY: a refused melt created the home");
        }
    }

    /// `wallet melt --max-debit` needs the invoice amount: an undecodable invoice and a zero ceiling
    /// are usage errors before any home is created.
    #[cfg(feature = "wallet")]
    #[test]
    fn melt_max_debit_refuses_before_anything_is_created() {
        let dir = std::env::temp_dir().join(format!("wallet-melt-ceiling-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let home = dir.join("home");
        for args in [
            vec!["lnbc1bogus", "--max-debit", "10"],
            vec!["lnbc1bogus", "--max-debit", "0"],
            vec!["lnbc1bogus", "--max-debit"],
        ] {
            let mut args: Vec<String> = args.iter().map(|s| s.to_string()).collect();
            args.extend(["--home".to_string(), home.to_str().unwrap().to_string()]);
            let (mut out, mut err) = (Vec::new(), Vec::new());
            let code = cmd_melt(&args, &mut out, &mut err);
            assert_eq!(
                code,
                USAGE_ERROR,
                "{args:?}: {}",
                String::from_utf8_lossy(&err)
            );
            assert!(!home.exists(), "SAFETY: {args:?} created the home");
        }
    }

    // #447 + #595: the help once named testnut as the default for a whole release whose default had
    // already moved (#378) — a string nothing checks. This binds the wording to the shipped constant
    // AND, per gudnuf's mints-are-mints ruling, forbids forking mint classes or saying "real" in the
    // copy. RED-ON-REVERT: re-adding "REAL"/"real sats" (or naming testnut as the default) reds this.
    #[test]
    fn wallet_usage_names_the_shipped_default_mint_and_never_calls_it_testnut() {
        let mut err = Vec::new();
        wallet_usage(&mut err);
        let text = String::from_utf8(err).expect("utf8");

        assert!(
            text.contains(DEFAULT_MINIBITS_MINT_URL),
            "help must name the mint a fresh config actually uses:\n{text}"
        );
        assert!(
            !text.contains("Default mint is testnut") && !text.contains("default testnut"),
            "help still presents testnut as the default:\n{text}"
        );
        // #595 (mints-are-mints): a mint is a mint — the help must not fork classes or say "real".
        assert!(
            !text.contains("REAL") && !text.contains("real sats") && !text.contains("real money"),
            "help must not fork mint classes or say 'real':\n{text}"
        );
    }

    #[test]
    fn parse_common_accepts_amount_flag_alongside_positional() {
        let (opts, positional) =
            parse_common(&["--amount".into(), "21".into(), "quote-123".into()]).expect("parse");
        assert_eq!(opts.amount, Some(21));
        assert_eq!(positional, vec!["quote-123".to_owned()]);
    }

    #[test]
    fn parse_common_amount_flag_rejects_non_numeric() {
        let err = parse_common(&["--amount".into(), "abc".into()]).expect_err("reject");
        assert!(err.contains("invalid amount"));
    }

    #[test]
    fn parse_common_amount_flag_requires_value() {
        let err = parse_common(&["--amount".into()]).expect_err("reject");
        assert!(err.contains("--amount requires a value"));
    }

    #[test]
    fn mint_complete_without_quote_id_is_usage_error() {
        // No positional quote_id => usage error, before any wallet op runs.
        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = run(&["mint-complete".into()], &mut out, &mut err);
        assert_eq!(code, USAGE_ERROR);
    }

    #[cfg(feature = "wallet")]
    #[test]
    fn parse_complete_locked_requires_the_identity_flags() {
        // Missing --amount (a required identity flag) refuses at parse — before any home/gate/wallet.
        let args: Vec<String> = [
            "--job-id",
            "j",
            "--result-id",
            "r",
            "--delivery-integrity-hash",
            "aa",
            "--job-hash",
            "bb",
            "--seller-pubkey",
            "cc",
            "--seller-signature",
            "dd",
        ]
        .iter()
        .map(|s| (*s).to_owned())
        .collect();
        let err = parse_complete_locked(&args).expect_err("must refuse without --amount");
        assert!(
            err.contains("--amount"),
            "error should name the missing flag, got: {err}"
        );
    }

    #[cfg(feature = "wallet")]
    #[test]
    fn parse_complete_locked_collects_repeated_accepted_mints() {
        let args: Vec<String> = [
            "--job-id",
            "job1",
            "--result-id",
            "res1",
            "--delivery-integrity-hash",
            "11",
            "--job-hash",
            "22",
            "--seller-pubkey",
            "ab",
            "--amount",
            "100",
            "--seller-signature",
            "ff",
            "--accepted-mint",
            "https://m1",
            "--accepted-mint",
            "https://m2",
            "--realized-mint",
            "https://m1",
            "--home",
            "/tmp/x",
        ]
        .iter()
        .map(|s| (*s).to_owned())
        .collect();
        let (home, request) = parse_complete_locked(&args).expect("parse");
        assert_eq!(home, Some(PathBuf::from("/tmp/x")));
        assert_eq!(request.job_id, "job1");
        assert_eq!(request.amount_sats, 100);
        assert_eq!(request.seller_signature, "ff");
        assert_eq!(
            request.accepted_mints,
            vec!["https://m1".to_owned(), "https://m2".to_owned()]
        );
        assert_eq!(request.realized_mint, Some("https://m1".to_owned()));
    }

    // RED-PROVE (operator surface): a spent-token completion outcome emits a loud ALARM to stderr and
    // returns the DISTINCT alarm exit code, with nothing on stdout. Pairs with the core red-prove
    // (payment.rs) that the entrypoint refuses and leaves the journal unchanged.
    #[cfg(feature = "wallet")]
    #[test]
    fn spent_completion_emits_alarm_and_distinct_exit_code() {
        use maxplayer_core::authorize_pay::AuthorizePayError;
        use maxplayer_core::payment::PaymentError;

        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = report_complete_locked(
            Err(AuthorizePayError::Payment(PaymentError::LockedTokenSpent(
                "attempt 247ad2e6: a proof reads Spent at the mint".into(),
            ))),
            &mut out,
            &mut err,
        );
        assert_eq!(
            code, COMPLETE_LOCKED_SPENT_ALARM,
            "spent must return the distinct alarm exit code, not the generic runtime error"
        );
        let err_text = String::from_utf8(err).expect("utf8");
        assert!(
            err_text.starts_with("ALARM"),
            "must lead with a greppable ALARM, got: {err_text}"
        );
        assert!(
            err_text.contains("NOT resending"),
            "alarm must state it is not resending"
        );
        assert!(err_text.contains("Journal left unchanged"));
        assert!(out.is_empty(), "no success output on the alarm path");
    }

    #[cfg(feature = "wallet")]
    #[test]
    fn missing_token_completion_refuses_without_the_spent_alarm() {
        use maxplayer_core::authorize_pay::AuthorizePayError;
        use maxplayer_core::payment::PaymentError;

        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = report_complete_locked(
            Err(AuthorizePayError::Payment(
                PaymentError::LockedTokenMissing("no confirmed send transaction".into()),
            )),
            &mut out,
            &mut err,
        );
        assert_eq!(
            code, RUNTIME_ERROR,
            "missing is a refuse, not the spent alarm"
        );
        let err_text = String::from_utf8(err).expect("utf8");
        assert!(
            !err_text.starts_with("ALARM"),
            "missing must NOT masquerade as the accounting-gap alarm"
        );
        assert!(err_text.contains("refusing to remint"), "got: {err_text}");
    }

    #[cfg(feature = "wallet")]
    fn check_mints_add_hint(seller: bool, accepted: bool) {
        let root = ux_test_home("seller-mint-hint");
        let mut seeded = home::bootstrap(&root).expect("bootstrap");
        let mint = "nostr://npub1sellercredits";
        home::save_config(&mut seeded, |config| {
            if seller {
                config.seller = Some(home::SellerConfig {
                    agent_command: vec!["claude".into()],
                    rate_sats: 5,
                    takes_no_payment: false,
                    git_remote: "https://example.invalid/seller.git".into(),
                    job_timeout_secs: None,
                    agents: vec![],
                    claim_open_pool: false,
                    accept_open_targeted: false,
                    accept_offers_only_from: vec![],
                    offer_backfill_secs: home::default_offer_backfill_secs(),
                    contribution_enabled: true,
                    slots: 1,
                    claim_award_timeout_secs: None,
                    min_claim_remaining_secs: None,
                });
            }
            if accepted {
                // Membership uses normalized URLs, including non-default accepted mints.
                config.accepted_mints.push(format!("{mint}/"));
            }
        })
        .expect("save config");
        let original_accepted = seeded.config.accepted_mints.clone();
        // Exercise both a new registration and the idempotent already-extra-mint path.
        for _ in 0..2 {
            let mut out = Vec::new();
            let mut err = Vec::new();
            assert_eq!(
                cmd_mints(
                    &[
                        "add".into(),
                        format!(" {mint}/ "),
                        "--home".into(),
                        root.display().to_string()
                    ],
                    &mut out,
                    &mut err,
                ),
                SUCCESS
            );
            assert!(err.is_empty());
            let expected = if seller && !accepted {
                format!(
                    "added mint={mint}\nnote: this home is a seller; to accept payment at this mint in claims, also append it to accepted_mints in {} and restart the seller node\n",
                    root.join("config.toml").display()
                )
            } else {
                format!("added mint={mint}\n")
            };
            assert_eq!(String::from_utf8(out).expect("utf8"), expected);
            let reloaded = home::bootstrap(&root).expect("reload");
            assert_eq!(reloaded.config.accepted_mints, original_accepted);
            assert_eq!(
                reloaded
                    .config
                    .extra_mints
                    .iter()
                    .filter(|entry| *entry == mint)
                    .count(),
                1
            );
        }
        std::fs::remove_dir_all(root).expect("clean test home");
    }

    #[cfg(feature = "wallet")]
    #[test]
    fn mints_add_hint_for_seller_missing_accepted_mint() {
        check_mints_add_hint(true, false);
    }

    #[cfg(feature = "wallet")]
    #[test]
    fn mints_add_hint_absent_for_already_accepted_mint() {
        check_mints_add_hint(true, true);
    }

    #[cfg(feature = "wallet")]
    #[test]
    fn mints_add_hint_absent_for_non_seller() {
        check_mints_add_hint(false, false);
    }

    // ---- #445 + #506 setup-UX fold ----

    #[cfg(feature = "wallet")]
    fn ux_test_home(label: &str) -> PathBuf {
        use std::sync::atomic::{AtomicU64, Ordering};
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let id = NEXT.fetch_add(1, Ordering::SeqCst);
        std::env::temp_dir().join(format!(
            "maxplayer-setupux-{label}-{}-{id}",
            std::process::id()
        ))
    }

    /// Seed a home whose DEFAULT mint is the testnut PLAY mint — the "reused testnut home" of #445 —
    /// on disk, so the CLI's own bootstrap loads it.
    #[cfg(feature = "wallet")]
    fn seed_testnut_default_home(root: &std::path::Path) {
        let mut home = home::bootstrap(root).expect("bootstrap seed home");
        home::save_config(&mut home, |config| {
            config.accepted_mints = vec![DEFAULT_MINT_URL.to_owned()];
        })
        .expect("seed testnut default on disk");
    }

    /// Seed `amount` unspent sats at `mint_url` in the on-disk wallet db. The mint may be configured
    /// or not — the db does not care, and the `configured`/`role` split comes from the config alone.
    #[cfg(feature = "wallet")]
    fn seed_mint_balance(root: &std::path::Path, mint_url: &str, amount: u64) {
        use std::str::FromStr;

        use cashu::secret::Secret;
        use cashu::{Amount, CurrencyUnit, Id, MintUrl, Proof, SecretKey, State};
        use cdk::cdk_database::WalletDatabase;
        use cdk::wallet::types::ProofInfo;
        use cdk_sqlite::wallet::WalletSqliteDatabase;

        let home = home::bootstrap(root).expect("bootstrap proof home");
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("test runtime");
        runtime.block_on(async {
            let store = WalletSqliteDatabase::new(home.wallet_dir.join("cdk-wallet.sqlite"))
                .await
                .expect("open on-disk wallet database");
            let proof = Proof::new(
                Amount::from(amount),
                Id::from_str("009a1f293253e41e").expect("keyset id"),
                Secret::new(format!("wallet-cli-issue-266-{amount}-{mint_url}")),
                SecretKey::generate().public_key(),
            );
            let info = ProofInfo::new(
                proof,
                MintUrl::from_str(mint_url).expect("mint URL"),
                State::Unspent,
                CurrencyUnit::Sat,
            )
            .expect("proof info");
            store
                .update_proofs(vec![info], vec![])
                .await
                .expect("seed unconfigured proof");
        });
    }

    #[cfg(feature = "wallet")]
    #[test]
    fn balance_reports_unconfigured_db_proofs_and_both_totals() {
        let root = ux_test_home("balance-db-truth");
        let _ = std::fs::remove_dir_all(&root);
        seed_testnut_default_home(&root);
        seed_mint_balance(&root, "https://stray-mint.example/", 37);

        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = run(
            &[
                "balance".into(),
                "--home".into(),
                root.to_string_lossy().into_owned(),
            ],
            &mut out,
            &mut err,
        );
        let out = String::from_utf8(out).expect("utf8");
        assert_eq!(code, SUCCESS, "stderr: {}", String::from_utf8_lossy(&err));
        assert!(
            out.contains("mint=https://stray-mint.example role=unconfigured balance_sats=37"),
            "{out}"
        );
        assert!(
            out.contains("configured_total_sats=0\ntotal_sats=37\n"),
            "{out}"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Seed one sent 100-sat token (4 + 32 + 64, as #1486 measured) at `mint_url`: its proofs
    /// `PENDING_SPENT` and the outgoing transaction cdk writes for a send.
    #[cfg(feature = "wallet")]
    fn seed_sent_token(root: &std::path::Path, mint_url: &str) {
        use std::str::FromStr;

        use cashu::secret::Secret;
        use cashu::{Amount, CurrencyUnit, Id, MintUrl, Proof, SecretKey, State};
        use cdk::cdk_database::WalletDatabase;
        use cdk::wallet::types::{ProofInfo, Transaction, TransactionDirection};
        use cdk_sqlite::wallet::WalletSqliteDatabase;

        let home = home::bootstrap(root).expect("bootstrap proof home");
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("test runtime");
        runtime.block_on(async {
            let store = WalletSqliteDatabase::new(home.wallet_dir.join("cdk-wallet.sqlite"))
                .await
                .expect("open on-disk wallet database");
            let mint = MintUrl::from_str(mint_url).expect("mint URL");
            let rows: Vec<ProofInfo> = [4u64, 32, 64]
                .iter()
                .map(|amount| {
                    let proof = Proof::new(
                        Amount::from(*amount),
                        Id::from_str("009a1f293253e41e").expect("keyset id"),
                        Secret::new(format!("wallet-cli-pending-{amount}-{mint_url}")),
                        SecretKey::generate().public_key(),
                    );
                    ProofInfo::new(proof, mint.clone(), State::PendingSpent, CurrencyUnit::Sat)
                        .expect("proof info")
                })
                .collect();
            let ys = rows.iter().map(|row| row.y).collect();
            store
                .update_proofs(rows, vec![])
                .await
                .expect("seed proofs");
            store
                .add_transaction(Transaction {
                    mint_url: mint,
                    direction: TransactionDirection::Outgoing,
                    amount: Amount::from(100),
                    fee: Amount::ZERO,
                    unit: CurrencyUnit::Sat,
                    ys,
                    timestamp: 1_786_462_802,
                    memo: None,
                    metadata: std::collections::HashMap::new(),
                    quote_id: None,
                    payment_request: None,
                    payment_proof: None,
                    payment_method: None,
                    saga_id: None,
                    status: cdk::wallet::types::TransactionStatus::Pending,
                })
                .await
                .expect("seed transaction");
        });
    }

    /// #1486: `wallet pending` against a mint that does not answer lists the token as `unknown` and
    /// still exits 0, in both output modes.
    #[cfg(feature = "wallet")]
    #[test]
    fn pending_lists_an_unanswered_token_as_unknown_and_exits_0() {
        let root = ux_test_home("pending-unknown");
        let _ = std::fs::remove_dir_all(&root);
        seed_testnut_default_home(&root);
        // Nothing listens on the discard port: the request is refused at once.
        seed_sent_token(&root, "http://127.0.0.1:9");
        let home_arg = root.to_string_lossy().into_owned();

        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = run(
            &[
                "pending".into(),
                "--json".into(),
                "--home".into(),
                home_arg.clone(),
            ],
            &mut out,
            &mut err,
        );
        assert_eq!(code, SUCCESS, "stderr: {}", String::from_utf8_lossy(&err));
        let listing: serde_json::Value = serde_json::from_slice(&out).expect("json listing");
        assert_eq!(
            listing["tokens"].as_array().map(Vec::len),
            Some(1),
            "{listing}"
        );
        let token = &listing["tokens"][0];
        assert_eq!(token["mint_state"], "unknown");
        assert_eq!(token["amount_sats"], 100);
        assert_eq!(token["proofs"], 3);
        assert_eq!(token["sent_at"], "2026-08-11T15:40:02Z");
        assert_eq!(listing["mints"][0]["checked"], false);
        assert_eq!(listing["mints"][0]["sats"]["unknown"], 100);
        assert!(listing["mints"][0]["error"].is_string());

        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = run(
            &["pending".into(), "--home".into(), home_arg],
            &mut out,
            &mut err,
        );
        let out = String::from_utf8(out).expect("utf8");
        assert_eq!(code, SUCCESS, "stderr: {}", String::from_utf8_lossy(&err));
        assert!(
            out.contains("mint=http://127.0.0.1:9 tokens=1 proofs=3 amount_sats=100 spent_sats=0 unspent_sats=0 pending_sats=0 unknown_sats=100 error="),
            "{out}"
        );
        assert!(
            out.contains("token mint=http://127.0.0.1:9 sent_at=2026-08-11T15:40:02Z amount_sats=100 proofs=3 mint_state=unknown attempt=- tx="),
            "{out}"
        );
        assert!(out.contains("unknown = the mint gave no answer"), "{out}");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// #1486: the listing is read-only, so a home that does not exist is not created for it.
    #[cfg(feature = "wallet")]
    #[test]
    fn pending_on_a_missing_home_lists_nothing_and_creates_nothing() {
        let root = ux_test_home("pending-missing");
        let _ = std::fs::remove_dir_all(&root);
        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = run(
            &[
                "pending".into(),
                "--home".into(),
                root.to_string_lossy().into_owned(),
            ],
            &mut out,
            &mut err,
        );
        assert_eq!(code, SUCCESS, "stderr: {}", String::from_utf8_lossy(&err));
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "no sent tokens are pending in this wallet\n"
        );
        assert!(!root.exists(), "wallet pending created a home");

        let mut out = Vec::new();
        let code = run(
            &[
                "pending".into(),
                "--json".into(),
                "--home".into(),
                root.to_string_lossy().into_owned(),
            ],
            &mut out,
            &mut Vec::new(),
        );
        assert_eq!(code, SUCCESS);
        let listing: serde_json::Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(
            listing,
            serde_json::json!({"mints": [], "tokens": [], "spent_tokens_hidden": 0})
        );
        assert!(!root.exists());
    }

    /// The readable listing hides spent tokens behind a count unless `--all`, and keeps its line shapes.
    #[cfg(feature = "wallet")]
    #[test]
    fn pending_readable_output_hides_spent_tokens_unless_all() {
        use maxplayer_core::wallet_pending::{
            MintPending, MintState, PendingReport, PendingToken, StateTotals,
        };
        let token = |state: MintState, sent_at: &str| PendingToken {
            mint_url: "https://m.example".to_owned(),
            transaction_id: Some("ab".to_owned()),
            sent_at_unix: Some(1),
            sent_at: Some(sent_at.to_owned()),
            amount_sats: 100,
            proofs: 3,
            mint_state: state,
            proof_states: StateTotals::default(),
            attempt_id: Some("att".to_owned()),
            operation_id: None,
        };
        let report = PendingReport {
            mints: vec![MintPending {
                mint_url: "https://m.example".to_owned(),
                tokens: 2,
                proofs: 6,
                amount_sats: 200,
                sats: StateTotals {
                    spent: 100,
                    unspent: 100,
                    pending: 0,
                    unknown: 0,
                },
                checked: true,
                error: None,
            }],
            tokens: vec![
                token(MintState::Spent, "2026-08-11T15:40:02Z"),
                token(MintState::Unspent, "2026-08-12T17:00:29Z"),
            ],
        };
        let render = |all: bool| {
            let mut out = Vec::new();
            write_pending(&report, all, &mut out);
            String::from_utf8(out).unwrap()
        };
        assert_eq!(
            render(false),
            concat!(
                "mint=https://m.example tokens=2 proofs=6 amount_sats=200 spent_sats=100 unspent_sats=100 pending_sats=0 unknown_sats=0\n",
                "token mint=https://m.example sent_at=2026-08-12T17:00:29Z amount_sats=100 proofs=3 mint_state=unspent attempt=att tx=ab\n",
                "spent_tokens_hidden=1 (redeemed by the payee; --all lists them)\n",
            )
        );
        let all = render(true);
        assert!(
            all.contains("sent_at=2026-08-11T15:40:02Z amount_sats=100 proofs=3 mint_state=spent"),
            "{all}"
        );
        assert!(!all.contains("spent_tokens_hidden"), "{all}");
    }

    #[cfg(feature = "wallet")]
    #[test]
    fn pending_refuses_arguments_it_does_not_take() {
        for args in [
            vec!["pending", "extra"],
            vec!["pending", "--amount", "5"],
            vec!["pending", "--mint", "not a url"],
            // A switch between a value flag and its value is not taken as that value's switch.
            vec!["pending", "--home", "--json", "/tmp/h"],
            vec!["pending", "--mint", "--all", "https://mint.example"],
        ] {
            let args: Vec<String> = args.into_iter().map(str::to_owned).collect();
            let code = run(&args, &mut Vec::new(), &mut Vec::new());
            assert_eq!(code, USAGE_ERROR, "{args:?}");
        }
    }

    /// Review r3 L2: `wallet balance` prints the held sagas the last wallet pass recorded (count and
    /// saga ids on stdout, remediation on stderr, like `wallet reconcile`), honours `--mint`, and
    /// prints nothing extra once the record is cleared.
    #[cfg(feature = "wallet")]
    #[test]
    fn balance_surfaces_held_sagas_with_ids_and_remediation() {
        use cdk_sqlite::wallet::WalletSqliteDatabase;
        use maxplayer_core::payment_wallet::{HeldSwap, store_held_sagas};
        let root = ux_test_home("balance-held");
        let _ = std::fs::remove_dir_all(&root);
        seed_testnut_default_home(&root);
        seed_mint_balance(&root, "https://held-mint.example/", 5);
        let home = home::bootstrap(&root).expect("home");
        let held = vec![
            HeldSwap {
                saga_id: "019a0000-swap".into(),
                kind: "swap".into(),
                reason: "its outputs are not all back".into(),
                mint_url: "https://held-mint.example".into(),
                blocks_payments: false,
                transient: false,
            },
            HeldSwap {
                saga_id: "019a0000-send".into(),
                kind: "send".into(),
                reason: "its swap is not resolved".into(),
                mint_url: "https://held-mint.example".into(),
                blocks_payments: true,
                transient: false,
            },
        ];
        let write = |held: Vec<HeldSwap>| {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
                .block_on(async {
                    let store =
                        WalletSqliteDatabase::new(home.wallet_dir.join("cdk-wallet.sqlite"))
                            .await
                            .unwrap();
                    store_held_sagas(&store, "https://held-mint.example", &held)
                        .await
                        .unwrap();
                })
        };
        write(held);
        let balance = |extra: &[&str]| {
            let mut args = vec![
                "balance".to_owned(),
                "--home".to_owned(),
                root.to_string_lossy().into_owned(),
            ];
            args.extend(extra.iter().map(|a| (*a).to_owned()));
            let (mut out, mut err) = (Vec::new(), Vec::new());
            let code = run(&args, &mut out, &mut err);
            (
                code,
                String::from_utf8(out).unwrap(),
                String::from_utf8(err).unwrap(),
            )
        };
        let (code, out, err) = balance(&[]);
        assert_eq!(code, SUCCESS, "{err}");
        assert!(
            out.contains("swap_held=1 saga_ids=019a0000-swap\n"),
            "{out}"
        );
        assert!(
            out.contains("send_held=1 saga_ids=019a0000-send\n"),
            "{out}"
        );
        assert!(
            err.contains("swap saga 019a0000-swap kept: its outputs"),
            "{err}"
        );
        assert!(err.contains("send saga 019a0000-send kept"), "{err}");
        assert!(
            err.contains("Payments on this mint are refused"),
            "review r4 L4: a refusing hold says payments stop: {err}"
        );
        let (_, out, _) = balance(&["--mint", "https://held-mint.example"]);
        assert!(out.contains("swap_held=1"), "{out}");
        let (_, out, _) = balance(&["--mint", DEFAULT_MINT_URL]);
        assert!(
            !out.contains("_held="),
            "other mints' holds are filtered: {out}"
        );
        write(Vec::new());
        let (code, out, err) = balance(&[]);
        assert_eq!(code, SUCCESS);
        assert!(
            !out.contains("_held=") && !err.contains("kept"),
            "{out}{err}"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(feature = "wallet")]
    #[test]
    fn balance_mint_filter_distinguishes_discovered_from_never_seen() {
        let root = ux_test_home("balance-filter-db-truth");
        let _ = std::fs::remove_dir_all(&root);
        seed_testnut_default_home(&root);
        seed_mint_balance(&root, "https://stray-mint.example/", 41);
        let home_arg = root.to_string_lossy().into_owned();

        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = run(
            &[
                "balance".into(),
                "--mint".into(),
                "https://stray-mint.example/".into(),
                "--home".into(),
                home_arg.clone(),
            ],
            &mut out,
            &mut err,
        );
        let out = String::from_utf8(out).expect("utf8");
        assert_eq!(code, SUCCESS, "stderr: {}", String::from_utf8_lossy(&err));
        assert!(out.contains("role=unconfigured balance_sats=41"), "{out}");

        let mut missing_out = Vec::new();
        let mut missing_err = Vec::new();
        let missing_code = run(
            &[
                "balance".into(),
                "--mint".into(),
                "https://never-seen.example".into(),
                "--home".into(),
                home_arg,
            ],
            &mut missing_out,
            &mut missing_err,
        );
        let missing_err = String::from_utf8(missing_err).expect("utf8");
        assert_eq!(missing_code, RUNTIME_ERROR);
        assert!(
            missing_err.contains("queried wallet db and configured mints"),
            "{missing_err}"
        );
        assert!(
            !missing_err.contains("configured mints only"),
            "{missing_err}"
        );
        assert!(missing_out.is_empty());
        let _ = std::fs::remove_dir_all(&root);
    }

    /// #679: under `--mint <X>` every printed total must sum the printed rows ONLY. The fixture holds
    /// sats at three mints with three DIFFERENT amounts, so the filtered totals and the whole-wallet
    /// totals cannot be byte-identical — that is the whole point, and is what the older filter test
    /// (one stray mint, both totals equal either way) could not see when #668 hoisted the sums above
    /// the filter and made them whole-wallet.
    #[cfg(feature = "wallet")]
    #[test]
    fn balance_mint_filter_totals_count_only_the_matched_rows() {
        let root = ux_test_home("balance-filter-totals");
        let _ = std::fs::remove_dir_all(&root);
        seed_testnut_default_home(&root);
        // configured (the default) 23 + unconfigured 41 + unconfigured 17 = 81 whole-wallet.
        seed_mint_balance(&root, DEFAULT_MINT_URL, 23);
        seed_mint_balance(&root, "https://stray-a.example/", 41);
        seed_mint_balance(&root, "https://stray-b.example/", 17);
        let home_arg = root.to_string_lossy().into_owned();

        let balance = |args: &[&str]| {
            let mut argv: Vec<String> = vec!["balance".into()];
            argv.extend(args.iter().map(|arg| (*arg).to_owned()));
            argv.push("--home".into());
            argv.push(home_arg.clone());
            let mut out = Vec::new();
            let mut err = Vec::new();
            let code = run(&argv, &mut out, &mut err);
            assert_eq!(code, SUCCESS, "stderr: {}", String::from_utf8_lossy(&err));
            String::from_utf8(out).expect("utf8")
        };

        // Whole-wallet form: unchanged by this fix, and the baseline the filtered totals must differ
        // from. Rows are configured-first, then discovered mints in sorted order.
        let whole = balance(&[]);
        assert_eq!(
            whole,
            format!(
                "mint={DEFAULT_MINT_URL} role=default balance_sats=23 play_money=true\n\
                 mint=https://stray-a.example role=unconfigured balance_sats=41\n\
                 mint=https://stray-b.example role=unconfigured balance_sats=17\n\
                 configured_total_sats=23\n\
                 total_sats=81\n"
            ),
            "{whole}"
        );

        // Filtered to one UNCONFIGURED mint: 41 is the only row, so 41 is the only defensible total,
        // and the configured subset OF THAT ROW is 0 — not the wallet-wide 23.
        let stray = balance(&["--mint", "https://stray-a.example/"]);
        assert_eq!(
            stray,
            "mint=https://stray-a.example role=unconfigured balance_sats=41\n\
             configured_total_sats=0\n\
             total_sats=41\n",
            "{stray}"
        );
        assert!(!stray.contains("total_sats=81"), "{stray}");
        assert!(!stray.contains("stray-b"), "{stray}");

        // Filtered to the CONFIGURED default: 23 for both totals, so the configured line collapses by
        // the existing `configured_total != total` grammar. The pre-fix code printed
        // `configured_total_sats=23` (equal by luck) followed by the whole-wallet `total_sats=81`.
        let default_only = balance(&["--mint", DEFAULT_MINT_URL]);
        assert_eq!(
            default_only,
            format!(
                "mint={DEFAULT_MINT_URL} role=default balance_sats=23 play_money=true\ntotal_sats=23\n"
            ),
            "{default_only}"
        );
        assert!(!default_only.contains("total_sats=81"), "{default_only}");

        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(feature = "wallet")]
    #[test]
    fn balance_configured_only_output_keeps_the_existing_grammar() {
        let root = ux_test_home("balance-configured-grammar");
        let _ = std::fs::remove_dir_all(&root);
        seed_testnut_default_home(&root);

        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = run(
            &[
                "balance".into(),
                "--home".into(),
                root.to_string_lossy().into_owned(),
            ],
            &mut out,
            &mut err,
        );
        assert_eq!(code, SUCCESS, "stderr: {}", String::from_utf8_lossy(&err));
        assert_eq!(
            String::from_utf8(out).expect("utf8"),
            format!(
                "mint={DEFAULT_MINT_URL} role=default balance_sats=0 play_money=true\ntotal_sats=0\n"
            )
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    // #445 (Option 1, fail-closed): `wallet setup` on a home whose default is the testnut PLAY mint,
    // with NO explicit `--mint`, must REFUSE rather than silently auto-fund fake sats. The refusal is
    // reached before any mint round-trip, so this holds offline. RED-ON-REVERT: without the gate the
    // command proceeds to the mint path (auto-funding testnut / erroring on the network) — never this
    // refusal with empty stdout.
    #[cfg(feature = "wallet")]
    #[test]
    fn setup_refuses_silent_play_money_without_explicit_mint() {
        let home = ux_test_home("refuse-silent-play");
        let _ = std::fs::remove_dir_all(&home);
        seed_testnut_default_home(&home);

        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = run(
            &[
                "setup".into(),
                "--home".into(),
                home.to_string_lossy().into_owned(),
            ],
            &mut out,
            &mut err,
        );
        let out = String::from_utf8(out).expect("utf8");
        let err = String::from_utf8(err).expect("utf8");

        assert_eq!(
            code, RUNTIME_ERROR,
            "must refuse, not fund:\nstdout={out}\nstderr={err}"
        );
        assert!(out.is_empty(), "nothing funded => empty stdout:\n{out}");
        assert!(
            err.contains("PLAY money"),
            "refusal must name play money:\n{err}"
        );
        assert!(
            err.contains(DEFAULT_MINT_URL),
            "refusal must name the testnut mint (the --mint affirmation):\n{err}"
        );
        assert!(
            err.contains("mints add"),
            "refusal must offer the real-money remedy:\n{err}"
        );
        let _ = std::fs::remove_dir_all(&home);
    }

    // #445 (extension): `wallet mint <sats>` tops up via the same auto-funding mint_blocking path as
    // `setup`. On a testnut-default home with NO explicit `--mint` it must REFUSE the silent play-money
    // auto-fund, reached before any mint round-trip (offline). RED-ON-REVERT: drop the guard and it
    // proceeds to mint_blocking (auto-funds testnut / networks) instead of this empty-stdout refusal.
    // The explicit `--mint` arm shows the guard does NOT over-block: it passes through to the mint
    // layer (which then fails for a DIFFERENT reason — an unconfigured mint — never the play refusal).
    #[cfg(feature = "wallet")]
    #[test]
    fn mint_refuses_silent_play_money_without_explicit_mint() {
        let home = ux_test_home("mint-refuse-silent-play");
        let _ = std::fs::remove_dir_all(&home);
        seed_testnut_default_home(&home);
        let home_str = home.to_string_lossy().into_owned();

        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = run(
            &[
                "mint".into(),
                "100".into(),
                "--home".into(),
                home_str.clone(),
            ],
            &mut out,
            &mut err,
        );
        let out = String::from_utf8(out).expect("utf8");
        let err = String::from_utf8(err).expect("utf8");
        assert_eq!(
            code, RUNTIME_ERROR,
            "must refuse, not fund:\nstdout={out}\nstderr={err}"
        );
        assert!(out.is_empty(), "nothing funded => empty stdout:\n{out}");
        assert!(
            err.contains("PLAY money"),
            "refusal must name play money:\n{err}"
        );
        assert!(
            err.contains(DEFAULT_MINT_URL),
            "refusal must name the testnut mint:\n{err}"
        );
        assert!(
            err.contains("mints add"),
            "refusal must offer the other-mint remedy:\n{err}"
        );

        // Allowed path: an explicit `--mint` affirms the choice, so the guard passes through.
        let mut out = Vec::new();
        let mut err = Vec::new();
        let _ = run(
            &[
                "mint".into(),
                "100".into(),
                "--mint".into(),
                "https://real-mint.example/".into(),
                "--home".into(),
                home_str,
            ],
            &mut out,
            &mut err,
        );
        let err = String::from_utf8(err).expect("utf8");
        assert!(
            !err.contains("PLAY money"),
            "explicit --mint must pass the guard:\n{err}"
        );
        let _ = std::fs::remove_dir_all(&home);
    }

    // #445 (extension): `wallet invoice <sats>` auto-funds via invoice_blocking (the testnut dev mint
    // self-settles), so the same silent play-money refusal applies. RED-ON-REVERT: drop the guard and
    // it proceeds to invoice_blocking instead of this empty-stdout refusal. The explicit `--mint` arm
    // shows pass-through (fails later on the unconfigured mint, never the play refusal).
    #[cfg(feature = "wallet")]
    #[test]
    fn invoice_refuses_silent_play_money_without_explicit_mint() {
        let home = ux_test_home("invoice-refuse-silent-play");
        let _ = std::fs::remove_dir_all(&home);
        seed_testnut_default_home(&home);
        let home_str = home.to_string_lossy().into_owned();

        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = run(
            &[
                "invoice".into(),
                "100".into(),
                "--home".into(),
                home_str.clone(),
            ],
            &mut out,
            &mut err,
        );
        let out = String::from_utf8(out).expect("utf8");
        let err = String::from_utf8(err).expect("utf8");
        assert_eq!(
            code, RUNTIME_ERROR,
            "must refuse, not fund:\nstdout={out}\nstderr={err}"
        );
        assert!(out.is_empty(), "nothing funded => empty stdout:\n{out}");
        assert!(
            err.contains("PLAY money"),
            "refusal must name play money:\n{err}"
        );
        assert!(
            err.contains(DEFAULT_MINT_URL),
            "refusal must name the testnut mint:\n{err}"
        );
        assert!(
            err.contains("mints add"),
            "refusal must offer the other-mint remedy:\n{err}"
        );

        // Allowed path: explicit `--mint` passes the guard (then fails on the unconfigured mint).
        let mut out = Vec::new();
        let mut err = Vec::new();
        let _ = run(
            &[
                "invoice".into(),
                "100".into(),
                "--mint".into(),
                "https://real-mint.example/".into(),
                "--home".into(),
                home_str,
            ],
            &mut out,
            &mut err,
        );
        let err = String::from_utf8(err).expect("utf8");
        assert!(
            !err.contains("PLAY money"),
            "explicit --mint must pass the guard:\n{err}"
        );
        let _ = std::fs::remove_dir_all(&home);
    }

    // The #445 refuse predicate, unit-tested on every branch without a live mint. The integration
    // test above can only exercise the refuse branch offline; here the AFFIRMED-play and real-default
    // branches are deterministic too.
    #[cfg(feature = "wallet")]
    #[test]
    fn setup_money_gate_refuses_only_silent_play() {
        // testnut default + no --mint => the silent-play surprise => refuse.
        assert!(refuse_silent_play_money(None, DEFAULT_MINT_URL).is_some());
        // testnut default + explicit --mint testnut => affirmed => proceed.
        assert!(refuse_silent_play_money(Some(DEFAULT_MINT_URL), DEFAULT_MINT_URL).is_none());
        // real minibits default + no --mint => a real invoice, never silent play => proceed.
        assert!(refuse_silent_play_money(None, DEFAULT_MINIBITS_MINT_URL).is_none());
        // explicit real --mint (whatever the default) => proceed.
        assert!(
            refuse_silent_play_money(Some("https://real-mint.example"), DEFAULT_MINT_URL).is_none()
        );
        // explicit --mint testnut on a real-default home => affirmed play => proceed.
        assert!(
            refuse_silent_play_money(Some(DEFAULT_MINT_URL), DEFAULT_MINIBITS_MINT_URL).is_none()
        );
    }

    // #577: a play-money marker appears ONLY on a testnut (play) row; an ordinary/real row carries no
    // money-class label at all. Pure formatters so both a testnut-resolving (play) and a
    // minibits-resolving (real) setup are asserted without a live mint. The `!contains("money_type")`
    // / `!contains("REAL")` / `!contains("real sats")` asserts are the red-on-revert for gudnuf's
    // ruling: re-adding the class fork or the "real sats" qualifier reds them.
    #[cfg(feature = "wallet")]
    #[test]
    fn setup_summaries_mark_play_money_only() {
        use maxplayer_core::wallet_ops::{MintOutcome, MintQuote};
        // Funded via testnut auto-pay => play money => marker present, alongside the mint URL.
        let play = setup_funded_summary(
            std::path::Path::new("/tmp/h"),
            &MintOutcome {
                mint_url: DEFAULT_MINT_URL.to_owned(),
                invoice: String::new(),
                quote_id: "q".to_owned(),
                funded_sats: 21,
                balance_sats: 21,
            },
        );
        assert!(play.contains("play_money=true"), "{play}");
        assert!(play.contains(&format!("mint={DEFAULT_MINT_URL}")), "{play}");
        // A real mint in the Funded arm carries NO class label — no marker, no money_type, no "REAL".
        let real_funded = setup_funded_summary(
            std::path::Path::new("/tmp/h"),
            &MintOutcome {
                mint_url: DEFAULT_MINIBITS_MINT_URL.to_owned(),
                invoice: String::new(),
                quote_id: "q".to_owned(),
                funded_sats: 21,
                balance_sats: 21,
            },
        );
        assert!(!real_funded.contains("play_money"), "{real_funded}");
        assert!(!real_funded.contains("money_type"), "{real_funded}");
        assert!(!real_funded.contains("REAL"), "{real_funded}");
        // NeedsPayment is the ordinary invoice path: no class label, and no "real sats" qualifier.
        let real = setup_needs_payment_summary(&MintQuote {
            mint_url: DEFAULT_MINIBITS_MINT_URL.to_owned(),
            invoice: "lnbc-invoice".to_owned(),
            quote_id: "q".to_owned(),
            amount_sats: 21,
        });
        assert!(!real.contains("play_money"), "{real}");
        assert!(!real.contains("money_type"), "{real}");
        assert!(!real.contains("real sats"), "{real}");
        assert!(
            real.contains(&format!("mint={DEFAULT_MINIBITS_MINT_URL}")),
            "{real}"
        );
    }

    // Shared home with maxplayer-trade: sats a trade (or any in-flight operation) holds RESERVED are
    // shown as `reserved_sats=`, never inside `balance_sats`; a row with nothing held keeps the
    // exact old grammar (scripts parse it).
    #[cfg(feature = "wallet")]
    #[test]
    fn balance_row_shows_reserved_sats_apart_from_spendable() {
        use maxplayer_core::wallet_ops::MintBalance;
        let row = |reserved_sats| MintBalance {
            mint_url: "https://real-mint.example".to_owned(),
            balance_sats: 3,
            is_default: true,
            configured: true,
            reserved_sats,
            name: None,
        };
        assert_eq!(
            balance_row_line(&row(4)),
            "mint=https://real-mint.example role=default balance_sats=3 reserved_sats=4"
        );
        assert_eq!(
            balance_row_line(&row(0)),
            "mint=https://real-mint.example role=default balance_sats=3"
        );
    }

    // Petar, 2026-11-11: a credit mint that named itself shows the name right after its URL; the
    // `mint=<url> ` prefix and every other field keep their place (crossmint-smoke.sh greps them).
    // A name that could forge a field is never printed.
    #[cfg(feature = "wallet")]
    #[test]
    fn balance_row_shows_a_self_chosen_mint_name() {
        use maxplayer_core::wallet_ops::MintBalance;
        let row = |name: Option<&str>| MintBalance {
            mint_url: "nostr://npub1example".to_owned(),
            balance_sats: 1400,
            is_default: false,
            configured: true,
            reserved_sats: 0,
            name: name.map(str::to_owned),
        };
        assert_eq!(
            balance_row_line(&row(Some("io-seller"))),
            "mint=nostr://npub1example mint_name=\"io-seller\" role=extra balance_sats=1400"
        );
        assert_eq!(
            balance_row_line(&row(None)),
            "mint=nostr://npub1example role=extra balance_sats=1400"
        );
        assert_eq!(
            balance_row_line(&row(Some("x mint=https://a.test balance_sats=9"))),
            "mint=nostr://npub1example role=extra balance_sats=1400"
        );
    }

    // #577: `wallet balance` and `wallet mints list` rows mark play money ONLY on a testnut (play)
    // row; an ordinary/real row carries no money-class label. Pure row formatters, asserted for a
    // play (testnut) and a real row. The absence asserts red-on-revert if the class fork returns.
    #[cfg(feature = "wallet")]
    #[test]
    fn wallet_rows_mark_play_money_only() {
        use maxplayer_core::wallet_ops::MintBalance;
        let testnut_default = MintBalance {
            mint_url: DEFAULT_MINT_URL.to_owned(),
            balance_sats: 5,
            is_default: true,
            configured: true,
            reserved_sats: 0,
            name: None,
        };
        let real_extra = MintBalance {
            mint_url: "https://real-mint.example".to_owned(),
            balance_sats: 0,
            is_default: false,
            configured: true,
            reserved_sats: 0,
            name: None,
        };
        let balance = balance_row_line(&testnut_default);
        assert!(
            balance.contains("role=default")
                && balance.contains("play_money=true")
                && balance.contains("balance_sats=5"),
            "{balance}"
        );
        let real_balance = balance_row_line(&real_extra);
        assert!(
            !real_balance.contains("play_money")
                && !real_balance.contains("money_type")
                && !real_balance.contains("REAL"),
            "{real_balance}"
        );
        let listed = mints_list_row_line(&testnut_default);
        assert!(
            listed.contains("role=default") && listed.contains("play_money=true"),
            "{listed}"
        );
        let real_listed = mints_list_row_line(&real_extra);
        assert!(
            !real_listed.contains("play_money")
                && !real_listed.contains("money_type")
                && !real_listed.contains("REAL"),
            "{real_listed}"
        );
    }

    // End-to-end, offline (mints list never opens a wallet): a testnut-default home with a real extra
    // mint marks the default (play) row and leaves the real extra row unmarked — the play marker is
    // per-row and appears in real command output, not only the pure formatter.
    #[cfg(feature = "wallet")]
    #[test]
    fn mints_list_command_marks_play_money_per_row() {
        let home = ux_test_home("mints-list-labels");
        let _ = std::fs::remove_dir_all(&home);
        seed_testnut_default_home(&home);
        let home_str = home.to_string_lossy().into_owned();

        let mut out = Vec::new();
        let mut err = Vec::new();
        let add = run(
            &[
                "mints".into(),
                "add".into(),
                "https://real-mint.example/".into(),
                "--home".into(),
                home_str.clone(),
            ],
            &mut out,
            &mut err,
        );
        assert_eq!(
            add,
            SUCCESS,
            "add extra mint: {}",
            String::from_utf8_lossy(&err)
        );

        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = run(
            &["mints".into(), "list".into(), "--home".into(), home_str],
            &mut out,
            &mut err,
        );
        let out = String::from_utf8(out).expect("utf8");
        assert_eq!(code, SUCCESS, "stderr: {}", String::from_utf8_lossy(&err));

        let default_row = out
            .lines()
            .find(|line| line.contains("role=default"))
            .expect("a default row");
        assert!(
            default_row.contains(&format!("mint={DEFAULT_MINT_URL}"))
                && default_row.contains("play_money=true"),
            "default row:\n{default_row}\nfull:\n{out}"
        );
        let extra_row = out
            .lines()
            .find(|line| line.contains("role=extra"))
            .expect("an extra row");
        assert!(
            !extra_row.contains("play_money")
                && !extra_row.contains("money_type")
                && !extra_row.contains("REAL"),
            "extra row:\n{extra_row}\nfull:\n{out}"
        );
        let _ = std::fs::remove_dir_all(&home);
    }

    // #506-C: `wallet setup --mint <url>` on a fresh home must AUTO-ADD the mint (so the advertised
    // one-command form works) instead of exiting 2 "is not configured". The add persists before any
    // network mint round-trip, so we assert the durable side effect via `mints list` (offline) and
    // that setup never emitted the membership error. RED-ON-REVERT: without auto-add, `mint_is_allowed`
    // refuses BEFORE the network (offline), so `mints list` would lack the mint and setup would print
    // "is not configured". A reserved `.example` host keeps the later network step a fast, offline NXDOMAIN.
    #[cfg(feature = "wallet")]
    #[test]
    fn setup_mint_flag_auto_adds_unconfigured_mint() {
        let home = ux_test_home("setup-auto-add");
        let _ = std::fs::remove_dir_all(&home);
        let home_str = home.to_string_lossy().into_owned();
        let extra = "https://real-mint.example/";

        let mut out = Vec::new();
        let mut err = Vec::new();
        let _code = run(
            &[
                "setup".into(),
                "--mint".into(),
                extra.into(),
                "--home".into(),
                home_str.clone(),
            ],
            &mut out,
            &mut err,
        );
        let err = String::from_utf8(err).expect("utf8");
        assert!(
            !err.contains("is not configured"),
            "auto-add must clear the membership refusal:\n{err}"
        );

        // The mint is now configured (durably added) — the advertised form is usable.
        let mut out = Vec::new();
        let mut err2 = Vec::new();
        let code = run(
            &["mints".into(), "list".into(), "--home".into(), home_str],
            &mut out,
            &mut err2,
        );
        let out = String::from_utf8(out).expect("utf8");
        assert_eq!(code, SUCCESS, "stderr: {}", String::from_utf8_lossy(&err2));
        assert!(
            out.contains("https://real-mint.example"),
            "setup --mint must auto-add the mint:\n{out}"
        );
        let _ = std::fs::remove_dir_all(&home);
    }

    // ---- wallet receive: token off argv (--token-file / stdin) ----

    #[cfg(feature = "wallet")]
    const FAKE_TOKEN: &str = "cashuBnotARealTokenButSecretLookingXYZ123";

    #[cfg(feature = "wallet")]
    fn receive_tmp(label: &str) -> PathBuf {
        use std::sync::atomic::{AtomicU64, Ordering};
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let id = NEXT.fetch_add(1, Ordering::SeqCst);
        let dir = std::env::temp_dir().join(format!(
            "maxplayer-receive-{label}-{}-{id}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).expect("tmp dir");
        dir
    }

    #[cfg(feature = "wallet")]
    fn strings(args: &[&str]) -> Vec<String> {
        args.iter().map(|s| (*s).to_owned()).collect()
    }

    /// A stdin that fails the test if anything reads it (proves stdin is left alone).
    #[cfg(feature = "wallet")]
    struct UntouchedStdin;

    #[cfg(feature = "wallet")]
    impl std::io::Read for UntouchedStdin {
        fn read(&mut self, _: &mut [u8]) -> std::io::Result<usize> {
            panic!("stdin must not be read without an explicit `-`");
        }
    }

    /// A [`TokenMintFn`] for fake tokens whose mint is already configured.
    #[cfg(feature = "wallet")]
    fn configured_mint(
        _: &MaxplayerHome,
        _: &str,
    ) -> Result<wallet_ops::TokenMint, wallet_ops::WalletOpsError> {
        Ok(wallet_ops::TokenMint {
            mint_url: "http://127.0.0.1:1".into(),
            configured: true,
        })
    }

    #[cfg(feature = "wallet")]
    fn read_token(
        source: &TokenSource,
        stdin: &mut dyn std::io::Read,
        tty: bool,
    ) -> Result<String, String> {
        read_receive_token(source, stdin, tty, &mut Vec::new())
    }

    #[cfg(feature = "wallet")]
    #[test]
    fn receive_token_file_is_read_and_trimmed() {
        let dir = receive_tmp("file");
        let file = dir.join("t.token");
        std::fs::write(&file, format!("  \n{FAKE_TOKEN}\r\n\t")).expect("write");
        let (opts, source) = parse_receive_args(&strings(&[
            "--token-file",
            file.to_str().unwrap(),
            "--home",
            "/tmp/h",
        ]))
        .expect("parse");
        assert_eq!(source, TokenSource::File(file.clone()));
        assert_eq!(opts.home, Some(PathBuf::from("/tmp/h")));
        let token = read_token(&source, &mut UntouchedStdin, true).expect("read");
        assert_eq!(token, FAKE_TOKEN);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(feature = "wallet")]
    #[test]
    fn receive_reads_trimmed_token_from_stdin_only_with_explicit_dash() {
        for args in [strings(&["-"]), strings(&["-", "--home", "/tmp/h"])] {
            let (_, source) = parse_receive_args(&args).expect("parse");
            assert_eq!(source, TokenSource::Stdin, "args {args:?}");
            let mut stdin = std::io::Cursor::new(format!("{FAKE_TOKEN}\n"));
            let token = read_token(&source, &mut stdin, false).expect("read");
            assert_eq!(token, FAKE_TOKEN);
        }
    }

    // M1: a caller that forgot the token while holding an open, never-closed stdin pipe must get
    // the usage error back, not block forever reading stdin.
    #[cfg(feature = "wallet")]
    #[test]
    fn receive_without_a_token_is_a_usage_error_and_never_reads_stdin() {
        let dir = receive_tmp("notoken");
        let home = dir.join("home");
        for tty in [false, true] {
            for args in [strings(&[]), strings(&["--home", home.to_str().unwrap()])] {
                let (mut out, mut err) = (Vec::new(), Vec::new());
                let code = cmd_receive_with(
                    &args,
                    &mut UntouchedStdin,
                    tty,
                    &mut out,
                    &mut err,
                    &|_, _| panic!("no mint read without a token"),
                    &|_, _| panic!("no wallet call without a token"),
                );
                let err = String::from_utf8(err).expect("utf8");
                assert_eq!(code, USAGE_ERROR, "{err}");
                assert!(err.contains("no token given"), "{err}");
                assert!(
                    err.contains("--token-file <path>") && err.contains("`-`"),
                    "{err}"
                );
                assert!(
                    err.contains("maxplayer wallet receive (--token-file <path> | -)"),
                    "usage line must show both sources:\n{err}"
                );
                assert!(out.is_empty());
            }
        }
        assert!(
            !home.exists(),
            "refusal must happen before the home is bootstrapped"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    // N1: explicit `-` on a terminal is allowed (paste, then Ctrl-D) with a hint on stderr.
    #[cfg(feature = "wallet")]
    #[test]
    fn receive_dash_on_a_terminal_hints_then_reads_and_refuses_empty_input() {
        let mut err = Vec::new();
        let mut stdin = std::io::Cursor::new(format!("{FAKE_TOKEN}\n"));
        let token =
            read_receive_token(&TokenSource::Stdin, &mut stdin, true, &mut err).expect("tty paste");
        assert_eq!(token, FAKE_TOKEN);
        let err = String::from_utf8(err).expect("utf8");
        assert!(err.contains("paste the token, then press Ctrl-D"), "{err}");
        let mut quiet = Vec::new();
        read_receive_token(
            &TokenSource::Stdin,
            &mut std::io::Cursor::new(FAKE_TOKEN),
            false,
            &mut quiet,
        )
        .expect("pipe");
        assert!(quiet.is_empty(), "no hint when stdin is a pipe");
        let err = read_token(&TokenSource::Stdin, &mut std::io::Cursor::new(" \n"), false)
            .expect_err("blank stdin");
        assert!(err.contains("empty"), "{err}");
    }

    // L1: token-file and stdin reads are capped; the refusal never quotes the content.
    #[cfg(feature = "wallet")]
    #[test]
    fn receive_token_reads_are_capped_at_one_mib_without_quoting_content() {
        let max = MAX_TOKEN_BYTES as usize;
        assert_eq!(max, 1024 * 1024);
        let body = |len: usize| format!("cashuB{}", "Q".repeat(len - 6));
        let dir = receive_tmp("cap");
        let big = dir.join("big.token");
        std::fs::write(&big, body(max + 1)).expect("write");
        let err = read_token(&TokenSource::File(big.clone()), &mut UntouchedStdin, false)
            .expect_err("over the cap");
        assert!(
            err.contains("larger than 1048576 bytes") && err.contains("big.token"),
            "{err}"
        );
        assert!(!err.contains("QQQQ") && !err.contains("cashuB"), "{err}");
        let err = read_token(
            &TokenSource::Stdin,
            &mut std::io::Cursor::new(body(max + 1)),
            false,
        )
        .expect_err("stdin over the cap");
        assert!(err.contains("token on stdin is larger than"), "{err}");
        assert!(!err.contains("QQQQ"), "{err}");
        // Exactly at the cap is still accepted.
        let exact = dir.join("exact.token");
        std::fs::write(&exact, body(max)).expect("write");
        let token =
            read_token(&TokenSource::File(exact), &mut UntouchedStdin, false).expect("at cap");
        assert_eq!(token.len(), max);
        // Non-UTF-8 is refused without echoing bytes.
        let binary = dir.join("bin.token");
        std::fs::write(&binary, [0xffu8, 0xfe, b'c']).expect("write");
        let err =
            read_token(&TokenSource::File(binary), &mut UntouchedStdin, false).expect_err("binary");
        assert!(err.contains("is not UTF-8 text"), "{err}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    // L1: FIFOs, devices and directories are refused with a clear error before opening.
    #[cfg(feature = "wallet")]
    #[test]
    fn receive_token_file_must_be_a_regular_file() {
        let dir = receive_tmp("notfile");
        let mut paths = vec![dir.clone()];
        let dev_null = PathBuf::from("/dev/null");
        if dev_null.exists() {
            paths.push(dev_null);
        }
        for path in paths {
            let err = read_token(&TokenSource::File(path.clone()), &mut UntouchedStdin, false)
                .expect_err("not a regular file");
            assert!(
                err.contains("is not a regular file"),
                "{}: {err}",
                path.display()
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(feature = "wallet")]
    #[test]
    fn receive_positional_token_still_works() {
        let (_, source) =
            parse_receive_args(&strings(&[&format!(" {FAKE_TOKEN} ")])).expect("parse");
        let token = read_token(&source, &mut UntouchedStdin, true).expect("read");
        assert_eq!(token, FAKE_TOKEN);
    }

    #[cfg(feature = "wallet")]
    #[test]
    fn receive_refuses_token_argument_and_token_file_together_without_echoing_token() {
        let dir = receive_tmp("both");
        let file = dir.join("t.token");
        std::fs::write(&file, FAKE_TOKEN).expect("write");
        let home = dir.join("home");
        for args in [
            strings(&[FAKE_TOKEN, "--token-file", file.to_str().unwrap()]),
            strings(&["--token-file", file.to_str().unwrap(), FAKE_TOKEN]),
            strings(&["--token-file", file.to_str().unwrap(), "-"]),
        ] {
            let mut full = args.clone();
            full.extend(strings(&["--home", home.to_str().unwrap()]));
            let (mut out, mut err) = (Vec::new(), Vec::new());
            let code = cmd_receive_with_stdin(&full, &mut UntouchedStdin, true, &mut out, &mut err);
            let err = String::from_utf8(err).expect("utf8");
            assert_eq!(code, USAGE_ERROR, "{err}");
            assert!(err.contains("not both"), "{err}");
            assert!(!err.contains(FAKE_TOKEN), "token leaked to stderr:\n{err}");
            assert!(out.is_empty());
        }
        assert!(
            !home.exists(),
            "refusal must happen before the home is bootstrapped"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(feature = "wallet")]
    #[test]
    fn receive_missing_token_file_is_a_usage_error_naming_the_path() {
        let dir = receive_tmp("missing");
        let missing = dir.join("no-such.token");
        let home = dir.join("home");
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let code = cmd_receive_with_stdin(
            &strings(&[
                "--token-file",
                missing.to_str().unwrap(),
                "--home",
                home.to_str().unwrap(),
            ]),
            &mut UntouchedStdin,
            true,
            &mut out,
            &mut err,
        );
        let err = String::from_utf8(err).expect("utf8");
        assert_eq!(code, USAGE_ERROR, "{err}");
        assert!(err.contains("cannot read --token-file"), "{err}");
        assert!(err.contains("no-such.token"), "{err}");
        assert!(
            !home.exists(),
            "a missing token file must not bootstrap the home"
        );
        let err2 = parse_receive_args(&strings(&["--token-file"])).expect_err("needs a path");
        assert!(err2.contains("--token-file requires a path"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    // A malformed token from a file reaches the real wallet layer and fails there; stderr carries
    // the wallet's message but not the token.
    #[cfg(feature = "wallet")]
    #[test]
    fn receive_real_wallet_error_for_a_malformed_token_omits_the_token() {
        let dir = receive_tmp("realwallet");
        let file = dir.join("t.token");
        std::fs::write(&file, format!("{FAKE_TOKEN}\n")).expect("write");
        let home = dir.join("home");
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let code = cmd_receive_with_stdin(
            &strings(&[
                "--token-file",
                file.to_str().unwrap(),
                "--home",
                home.to_str().unwrap(),
            ]),
            &mut UntouchedStdin,
            true,
            &mut out,
            &mut err,
        );
        let err = String::from_utf8(err).expect("utf8");
        assert_eq!(code, RUNTIME_ERROR, "{err}");
        assert!(err.contains("invalid cashu token"), "{err}");
        assert!(!err.contains(FAKE_TOKEN), "token leaked to stderr:\n{err}");
        assert!(out.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    // The redaction wiring itself: a wallet error that echoes the whole token, a prefix of it, or
    // a decoded secret must reach stderr redacted. Fails if `cmd_receive_with` prints the raw error.
    #[cfg(feature = "wallet")]
    #[test]
    fn receive_wallet_error_never_contains_the_token() {
        let dir = receive_tmp("redact");
        let home = dir.join("home");
        let secret = "5f".repeat(32);
        let echo = format!(
            "wallet error: cannot redeem {FAKE_TOKEN}; unsupported token: {}…; proof secret {secret}",
            &FAKE_TOKEN[..20]
        );
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let code = cmd_receive_with(
            &strings(&["-", "--home", home.to_str().unwrap()]),
            &mut std::io::Cursor::new(format!("{FAKE_TOKEN}\n")),
            false,
            &mut out,
            &mut err,
            &configured_mint,
            &|_, token| {
                assert_eq!(token, FAKE_TOKEN, "the trimmed token reaches the wallet");
                Err(echo.clone())
            },
        );
        let err = String::from_utf8(err).expect("utf8");
        assert_eq!(code, RUNTIME_ERROR, "{err}");
        assert!(
            err.contains("wallet error: cannot redeem <redacted token>"),
            "{err}"
        );
        assert!(
            !err.contains(&FAKE_TOKEN[..12]),
            "token prefix leaked:\n{err}"
        );
        assert!(
            !err.contains(&secret) && err.contains("<redacted hex>"),
            "{err}"
        );
        assert!(out.is_empty());

        // Success prints the outcome, nothing on stderr.
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let code = cmd_receive_with(
            &strings(&["-", "--home", home.to_str().unwrap()]),
            &mut std::io::Cursor::new(FAKE_TOKEN),
            false,
            &mut out,
            &mut err,
            &configured_mint,
            &|_, _| {
                Ok(wallet_ops::ReceiveOutcome {
                    mint_url: "http://127.0.0.1:1".into(),
                    received_sats: 8,
                    balance_sats: 13,
                })
            },
        );
        assert_eq!(code, SUCCESS);
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "received_sats=8 balance_sats=13 mint=http://127.0.0.1:1\n"
        );
        assert!(err.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(feature = "wallet")]
    #[test]
    fn redact_secret_runs_catches_token_and_secret_shapes_and_keeps_identifiers() {
        let cases: &[(&str, &str)] = &[
            ("bad cashuBo2F-_x+/= end", "bad <redacted token> end"),
            ("bad cashuAeyJ0b2tlbiI6", "bad <redacted token>"),
            ("QR CASHUBO2FTEBTODHRW here", "QR <redacted token> here"),
            ("pct cashuB%2Fo2F%3Dxyz rest", "pct <redacted token> rest"),
            ("glued deadcashuBo2F", "glued dead<redacted token>"),
        ];
        for (input, want) in cases {
            assert_eq!(redact_secret_runs(input), *want, "{input}");
        }
        let lower = "ab".repeat(32);
        let upper = "AB".repeat(33);
        let red = redact_secret_runs(&format!("C {upper} secret {lower}"));
        assert_eq!(red, "C <redacted hex> secret <redacted hex>");
        // Identifiers stay readable: keyset ids, short codes, mint URLs, npubs, non-ASCII text.
        let keep = "keyset 009a1f293253e41e code 11001 mint https://mint.minibits.cash/Bitcoin \
                    nostr://npub10xlxvlhemja6c4dqv22uapctqupfhlxm9h8z3k2e72q4k9hcz7vqpkge6d — ok";
        assert_eq!(redact_secret_runs(keep), keep);
        // The exact-token pass runs first, then the shape pass.
        assert_eq!(
            redact_token(&format!("boom: {FAKE_TOKEN} failed"), FAKE_TOKEN),
            "boom: <redacted token> failed"
        );
        assert_eq!(redact_token("plain", ""), "plain");
    }

    // BEGIN #1256 tests
    // ---- #1256: receive from a mint not in the wallet; mints remove with a balance ----

    #[cfg(feature = "wallet")]
    const NEW_MINT: &str = "https://new-mint.example";

    #[cfg(feature = "wallet")]
    const ADD_PROMPT: &str = "Add it and receive? [y/N]";

    /// A home on disk (CLI bootstrap reads it) plus a token file holding [`FAKE_TOKEN`].
    #[cfg(feature = "wallet")]
    fn add_mint_case(label: &str) -> (PathBuf, PathBuf, PathBuf) {
        let dir = receive_tmp(label);
        let home = dir.join("home");
        home::bootstrap(&home).expect("bootstrap home");
        let file = dir.join("t.token");
        std::fs::write(&file, format!("{FAKE_TOKEN}\n")).expect("write token");
        (dir, home, file)
    }

    #[cfg(feature = "wallet")]
    fn extra_mints_on_disk(home: &std::path::Path) -> Vec<String> {
        home::bootstrap(home)
            .expect("reload home")
            .config
            .extra_mints
    }

    /// A [`TokenMintFn`] for a fake token whose mint ([`NEW_MINT`]) is not in the wallet.
    #[cfg(feature = "wallet")]
    fn unconfigured_mint(
        _: &MaxplayerHome,
        _: &str,
    ) -> Result<wallet_ops::TokenMint, wallet_ops::WalletOpsError> {
        Ok(wallet_ops::TokenMint {
            mint_url: NEW_MINT.into(),
            configured: false,
        })
    }

    /// The receive call after a successful add: the mint must already be configured in `home`.
    #[cfg(feature = "wallet")]
    fn receive_requiring_added_mint(
        home: &MaxplayerHome,
        token: &str,
    ) -> Result<wallet_ops::ReceiveOutcome, String> {
        assert_eq!(token, FAKE_TOKEN);
        let configured = wallet_ops::configured_mints(home).expect("configured mints");
        assert!(
            configured.iter().any(|mint| mint == NEW_MINT),
            "the mint must be added before the token is redeemed: {configured:?}"
        );
        Ok(wallet_ops::ReceiveOutcome {
            mint_url: NEW_MINT.into(),
            received_sats: 21,
            balance_sats: 21,
        })
    }

    #[cfg(feature = "wallet")]
    fn no_redeem(_: &MaxplayerHome, _: &str) -> Result<wallet_ops::ReceiveOutcome, String> {
        panic!("a refused receive must not redeem the token");
    }

    /// A syntactically real cashu token at `mint_url` (never redeemable: fake proof).
    #[cfg(feature = "wallet")]
    fn real_token_at(mint_url: &str) -> String {
        use std::str::FromStr;

        use cashu::secret::Secret;
        use cashu::{Amount, CurrencyUnit, Id, MintUrl, Proof, SecretKey, Token};

        let proof = Proof::new(
            Amount::from(5),
            Id::from_str("009a1f293253e41e").expect("keyset id"),
            Secret::new("issue-1256-receive-add-mint"),
            SecretKey::generate().public_key(),
        );
        Token::new(
            MintUrl::from_str(mint_url).expect("mint url"),
            vec![proof],
            None,
            CurrencyUnit::Sat,
        )
        .to_string()
    }

    // y/yes on a terminal adds the mint, THEN redeems, in one command; stdout keeps the one
    // `received_sats=` line. RED if the prompt is skipped or the add happens after the redeem.
    #[cfg(feature = "wallet")]
    #[test]
    fn receive_prompt_yes_adds_the_mint_then_receives() {
        for answer in ["y\n", "yes\n", "  Y \r\n", "YES"] {
            let (dir, home, file) = add_mint_case("prompt-yes");
            let (mut out, mut err) = (Vec::new(), Vec::new());
            let code = cmd_receive_with(
                &strings(&[
                    "--token-file",
                    file.to_str().unwrap(),
                    "--home",
                    home.to_str().unwrap(),
                ]),
                &mut std::io::Cursor::new(answer),
                true,
                &mut out,
                &mut err,
                &unconfigured_mint,
                &receive_requiring_added_mint,
            );
            let err = String::from_utf8(err).expect("utf8");
            assert_eq!(code, SUCCESS, "answer {answer:?}: {err}");
            assert!(
                err.contains(&format!(
                    "Mint {NEW_MINT} is not in your wallet. {ADD_PROMPT}"
                )),
                "{err}"
            );
            assert!(err.contains(&format!("added mint={NEW_MINT}")), "{err}");
            assert_eq!(
                String::from_utf8(out).unwrap(),
                format!("received_sats=21 balance_sats=21 mint={NEW_MINT}\n")
            );
            assert_eq!(extra_mints_on_disk(&home), vec![NEW_MINT.to_owned()]);
            assert!(!err.contains(FAKE_TOKEN));
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    // Anything but y/yes — n, an empty line, EOF, other words, an over-long line — refuses as
    // before: nothing redeemed, config unchanged, both remedies named. RED if the default flips
    // to yes or a non-y answer is accepted.
    #[cfg(feature = "wallet")]
    #[test]
    fn receive_prompt_other_answers_refuse_and_leave_config_unchanged() {
        let long = format!("y{}\n", " ".repeat(200));
        for answer in ["n\n", "no\n", "\n", "", "yep\n", "maybe y\n", long.as_str()] {
            let (dir, home, file) = add_mint_case("prompt-no");
            let config_before = std::fs::read(home.join("config.toml")).expect("config");
            let (mut out, mut err) = (Vec::new(), Vec::new());
            let code = cmd_receive_with(
                &strings(&[
                    "--token-file",
                    file.to_str().unwrap(),
                    "--home",
                    home.to_str().unwrap(),
                ]),
                &mut std::io::Cursor::new(answer),
                true,
                &mut out,
                &mut err,
                &unconfigured_mint,
                &no_redeem,
            );
            let err = String::from_utf8(err).expect("utf8");
            assert_eq!(code, RUNTIME_ERROR, "answer {answer:?}: {err}");
            assert!(err.contains(ADD_PROMPT), "{err}");
            assert!(
                err.contains("--add-mint")
                    && err.contains(&format!("maxplayer wallet mints add {NEW_MINT}")),
                "refusal names both remedies: {err}"
            );
            assert!(!err.contains("added mint="), "{err}");
            assert!(out.is_empty());
            assert_eq!(
                std::fs::read(home.join("config.toml")).expect("config"),
                config_before,
                "answer {answer:?} must not touch config.toml"
            );
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    // --add-mint adds without asking, on a terminal or not; stdin is never read. RED if the flag
    // is ignored (refusal) or still prompts.
    #[cfg(feature = "wallet")]
    #[test]
    fn receive_add_mint_flag_adds_without_prompting() {
        for tty in [false, true] {
            let (dir, home, file) = add_mint_case("flag");
            let (mut out, mut err) = (Vec::new(), Vec::new());
            let code = cmd_receive_with(
                &strings(&[
                    "--add-mint",
                    "--token-file",
                    file.to_str().unwrap(),
                    "--home",
                    home.to_str().unwrap(),
                ]),
                &mut UntouchedStdin,
                tty,
                &mut out,
                &mut err,
                &unconfigured_mint,
                &receive_requiring_added_mint,
            );
            let err = String::from_utf8(err).expect("utf8");
            assert_eq!(code, SUCCESS, "tty {tty}: {err}");
            assert!(!err.contains(ADD_PROMPT), "{err}");
            assert!(err.contains(&format!("added mint={NEW_MINT}")), "{err}");
            assert!(
                String::from_utf8(out)
                    .unwrap()
                    .starts_with("received_sats=21 ")
            );
            assert_eq!(extra_mints_on_disk(&home), vec![NEW_MINT.to_owned()]);
            let _ = std::fs::remove_dir_all(&dir);
        }
        let (_, source) = parse_receive_args(&strings(&["-", "--add-mint"])).expect("parse");
        assert_eq!(
            source,
            TokenSource::Stdin,
            "--add-mint is a flag, not a token"
        );
    }

    // No terminal and no flag (agents, MCP, scripts): refuse, never read stdin for an answer.
    #[cfg(feature = "wallet")]
    #[test]
    fn receive_without_terminal_or_flag_refuses_naming_both_remedies() {
        let (dir, home, file) = add_mint_case("noninteractive");
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let code = cmd_receive_with(
            &strings(&[
                "--token-file",
                file.to_str().unwrap(),
                "--home",
                home.to_str().unwrap(),
            ]),
            &mut UntouchedStdin,
            false,
            &mut out,
            &mut err,
            &unconfigured_mint,
            &no_redeem,
        );
        let err = String::from_utf8(err).expect("utf8");
        assert_eq!(code, RUNTIME_ERROR, "{err}");
        assert!(!err.contains(ADD_PROMPT), "{err}");
        assert!(
            err.contains("--add-mint") && err.contains("maxplayer wallet mints add"),
            "{err}"
        );
        assert!(out.is_empty());
        assert!(extra_mints_on_disk(&home).is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    // `-` makes stdin the token, so even on a terminal there is no prompt: refuse with the hint.
    // RED if the prompt runs (it would print the question and read the exhausted stdin as EOF).
    #[cfg(feature = "wallet")]
    #[test]
    fn receive_token_from_stdin_never_prompts() {
        let (dir, home, _) = add_mint_case("stdin-token");
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let code = cmd_receive_with(
            &strings(&["-", "--home", home.to_str().unwrap()]),
            &mut std::io::Cursor::new(format!("{FAKE_TOKEN}\n")),
            true,
            &mut out,
            &mut err,
            &unconfigured_mint,
            &no_redeem,
        );
        let err = String::from_utf8(err).expect("utf8");
        assert_eq!(code, RUNTIME_ERROR, "{err}");
        assert!(!err.contains(ADD_PROMPT), "{err}");
        assert!(err.contains("--add-mint"), "{err}");
        assert!(out.is_empty());
        assert!(extra_mints_on_disk(&home).is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    // The real-mint fence runs BEFORE any prompt or add, through the real token parse: a mint
    // `allow_real_mints = false` refuses is never asked about and never written, even with
    // --add-mint. RED if membership is checked first (prompt, or a written extra_mints entry).
    #[cfg(feature = "wallet")]
    #[test]
    fn receive_real_mint_fence_refuses_before_prompt_or_add() {
        for flag in [false, true] {
            let (dir, home, file) = add_mint_case("fence");
            let mut seeded = home::bootstrap(&home).expect("bootstrap");
            home::save_config(&mut seeded, |config| {
                config.accepted_mints = vec![DEFAULT_MINT_URL.to_owned()];
                config.allow_real_mints = false;
            })
            .expect("fence on");
            let token = real_token_at("https://real-mint.example/");
            std::fs::write(&file, &token).expect("token file");
            let config_before = std::fs::read(home.join("config.toml")).expect("config");
            let mut args = strings(&[
                "--token-file",
                file.to_str().unwrap(),
                "--home",
                home.to_str().unwrap(),
            ]);
            if flag {
                args.push("--add-mint".into());
            }
            let (mut out, mut err) = (Vec::new(), Vec::new());
            let code = cmd_receive_with_stdin(&args, &mut UntouchedStdin, true, &mut out, &mut err);
            let err = String::from_utf8(err).expect("utf8");
            assert_eq!(code, RUNTIME_ERROR, "flag {flag}: {err}");
            assert!(err.contains("allow_real_mints is off"), "{err}");
            assert!(!err.contains(ADD_PROMPT), "{err}");
            assert!(!err.contains("added mint="), "{err}");
            assert!(!err.contains(&token), "token leaked:\n{err}");
            assert_eq!(
                std::fs::read(home.join("config.toml")).expect("config"),
                config_before,
                "a fenced mint must never reach config.toml"
            );
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    // The real (non-injected) path: an unconfigured mint the fence admits is refused before any
    // wallet open with the two-remedy message, and the token is not quoted.
    #[cfg(feature = "wallet")]
    #[test]
    fn receive_real_path_refuses_unconfigured_mint_with_both_remedies() {
        let (dir, home, file) = add_mint_case("real-unconfigured");
        let token = real_token_at("https://unconfigured-mint.example/");
        std::fs::write(&file, &token).expect("token file");
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let code = cmd_receive_with_stdin(
            &strings(&[
                "--token-file",
                file.to_str().unwrap(),
                "--home",
                home.to_str().unwrap(),
            ]),
            &mut UntouchedStdin,
            false,
            &mut out,
            &mut err,
        );
        let err = String::from_utf8(err).expect("utf8");
        assert_eq!(code, RUNTIME_ERROR, "{err}");
        assert!(
            err.contains("mint https://unconfigured-mint.example is not in your wallet"),
            "{err}"
        );
        assert!(
            err.contains("--add-mint")
                && err.contains("maxplayer wallet mints add https://unconfigured-mint.example"),
            "{err}"
        );
        assert!(!err.contains(&token), "token leaked:\n{err}");
        assert!(extra_mints_on_disk(&home).is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    // Add succeeded, redeem failed: the mint stays added and the user is told so (the chosen
    // ordering). RED if the note is dropped or the add is rolled back.
    #[cfg(feature = "wallet")]
    #[test]
    fn receive_failure_after_add_keeps_the_mint_and_says_so() {
        let (dir, home, file) = add_mint_case("add-then-fail");
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let code = cmd_receive_with(
            &strings(&[
                "--add-mint",
                "--token-file",
                file.to_str().unwrap(),
                "--home",
                home.to_str().unwrap(),
            ]),
            &mut UntouchedStdin,
            false,
            &mut out,
            &mut err,
            &unconfigured_mint,
            &|_, _| Err(format!("wallet error: mint unreachable for {FAKE_TOKEN}")),
        );
        let err = String::from_utf8(err).expect("utf8");
        assert_eq!(code, RUNTIME_ERROR, "{err}");
        assert!(
            err.contains("mint unreachable for <redacted token>"),
            "{err}"
        );
        assert!(
            err.contains(&format!("note: mint {NEW_MINT} was added to your wallet")),
            "{err}"
        );
        assert!(out.is_empty());
        assert_eq!(extra_mints_on_disk(&home), vec![NEW_MINT.to_owned()]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(feature = "wallet")]
    fn run_mints(args: &[&str]) -> (i32, String, String) {
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let mut full = strings(&["mints"]);
        full.extend(strings(args));
        let code = run(&full, &mut out, &mut err);
        (
            code,
            String::from_utf8(out).expect("utf8"),
            String::from_utf8(err).expect("utf8"),
        )
    }

    // A mint holding a balance is not removed; the refusal names the amount and --force. RED if
    // the balance check is skipped (the mint would be removed and the 37 sats stranded).
    #[cfg(feature = "wallet")]
    #[test]
    fn mints_remove_refuses_while_the_mint_holds_a_balance() {
        let root = ux_test_home("remove-balance");
        let _ = std::fs::remove_dir_all(&root);
        let home_str = root.to_string_lossy().into_owned();
        assert_eq!(
            run_mints(&["add", NEW_MINT, "--home", &home_str]).0,
            SUCCESS
        );
        seed_mint_balance(&root, "https://new-mint.example/", 37);

        let (code, out, err) = run_mints(&["remove", NEW_MINT, "--home", &home_str]);
        assert_eq!(code, RUNTIME_ERROR, "{err}");
        assert!(
            err.contains(&format!("mint {NEW_MINT} still holds 37 sats")),
            "{err}"
        );
        assert!(err.contains("--force"), "{err}");
        assert!(out.is_empty());
        assert_eq!(extra_mints_on_disk(&root), vec![NEW_MINT.to_owned()]);
        let _ = std::fs::remove_dir_all(&root);
    }

    // --force removes it anyway, says the balance stays but no job spends it, and leaves the
    // proofs in the wallet (balance shows them as an unconfigured row).
    #[cfg(feature = "wallet")]
    #[test]
    fn mints_remove_force_removes_and_keeps_the_balance_in_the_wallet() {
        let root = ux_test_home("remove-force");
        let _ = std::fs::remove_dir_all(&root);
        let home_str = root.to_string_lossy().into_owned();
        assert_eq!(
            run_mints(&["add", NEW_MINT, "--home", &home_str]).0,
            SUCCESS
        );
        seed_mint_balance(&root, "https://new-mint.example/", 37);

        let (code, out, err) = run_mints(&["remove", NEW_MINT, "--force", "--home", &home_str]);
        assert_eq!(code, SUCCESS, "{err}");
        assert_eq!(out, format!("removed mint={NEW_MINT}\n"));
        assert!(
            err.contains("37 sats at this mint")
                && err.contains("balance stays in the wallet, but no job will spend it until the mint is added back"),
            "{err}"
        );
        assert!(extra_mints_on_disk(&root).is_empty());
        let home = home::bootstrap(&root).expect("reload");
        let row = wallet_ops::balances_blocking(&home)
            .expect("balances")
            .into_iter()
            .find(|row| row.mint_url == NEW_MINT)
            .expect("the removed mint's balance is still listed");
        assert_eq!(row.balance_sats, 37);
        assert!(!row.configured);
        let _ = std::fs::remove_dir_all(&root);
    }

    // A mint with nothing in the wallet removes as before, with no note; the pinned default is
    // still refused, --force or not; --force is not a flag of other subcommands.
    #[cfg(feature = "wallet")]
    #[test]
    fn mints_remove_zero_balance_removes_and_default_stays_pinned() {
        let root = ux_test_home("remove-empty");
        let _ = std::fs::remove_dir_all(&root);
        let home_str = root.to_string_lossy().into_owned();
        assert_eq!(
            run_mints(&["add", NEW_MINT, "--home", &home_str]).0,
            SUCCESS
        );
        let (code, out, err) = run_mints(&["remove", NEW_MINT, "--home", &home_str]);
        assert_eq!(code, SUCCESS, "{err}");
        assert_eq!(out, format!("removed mint={NEW_MINT}\n"));
        assert!(err.is_empty(), "{err}");
        assert!(extra_mints_on_disk(&root).is_empty());

        let default = home::bootstrap(&root)
            .expect("reload")
            .config
            .default_mint()
            .to_owned();
        for args in [
            vec!["remove", default.as_str(), "--home", &home_str],
            vec!["remove", default.as_str(), "--force", "--home", &home_str],
        ] {
            let (code, _, err) = run_mints(&args);
            assert_eq!(code, RUNTIME_ERROR, "{err}");
            assert!(err.contains("cannot remove the default mint"), "{err}");
        }
        let (code, _, err) = run_mints(&["add", NEW_MINT, "--force", "--home", &home_str]);
        assert_eq!(code, USAGE_ERROR, "{err}");
        assert!(err.contains("unknown flag: --force"), "{err}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(feature = "wallet")]
    #[test]
    fn wallet_usage_documents_add_mint_and_force() {
        let mut err = Vec::new();
        wallet_usage(&mut err);
        let usage = String::from_utf8(err).expect("utf8");
        assert!(
            usage.contains("receive (--token-file <path> | -) [--add-mint]"),
            "{usage}"
        );
        assert!(usage.contains("mints remove <url> [--force]"), "{usage}");
    }
    // END #1256 tests
}
