//! Money effects retain exact output material; no CDK melt saga is used.
use crate::{
    journal::Journal,
    mint,
    wallet::{database, wallet},
};
use anyhow::{Context, Result, ensure};
use cashu::nuts::nut00::ProofsMethods;
use cashu::{nuts::*, secret::Secret};
use cdk::{amount::SplitTarget, cdk_database::WalletDatabase};
use cdk_common::wallet::ProofInfo;
use maxplayer_core::cdk_keysets::WalletKeysets;
use serde::{Deserialize, Serialize};
use std::{collections::HashSet, path::Path};

#[derive(Clone, Serialize, Deserialize)]
struct Output {
    message: BlindedMessage,
    secret: Secret,
    r: String,
}
fn outputs(p: PreMintSecrets) -> Vec<Output> {
    p.secrets
        .into_iter()
        .map(|o| Output {
            message: o.blinded_message,
            secret: o.secret,
            r: hex::encode(o.r.to_secret_bytes()),
        })
        .collect()
}
async fn restore(mint: &str, out: &[Output]) -> Result<(Vec<Output>, Vec<BlindSignature>)> {
    let r: RestoreResponse = mint::rpc(
        mint,
        "restore",
        &RestoreRequest {
            outputs: out.iter().map(|o| o.message.clone()).collect(),
        },
    )
    .await?;
    ensure!(
        r.outputs.len() == r.signatures.len(),
        "incomplete restore pairs"
    );
    let mut seen = HashSet::new();
    let mut selected = vec![];
    for (m, s) in r.outputs.iter().zip(&r.signatures) {
        ensure!(seen.insert(m.blinded_secret), "duplicate restored output");
        let o = out
            .iter()
            .find(|o| o.message.blinded_secret == m.blinded_secret)
            .context("unknown restored output")?;
        ensure!(
            m.keyset_id == o.message.keyset_id
                && s.keyset_id == m.keyset_id
                && (m.amount == o.message.amount || s.amount == m.amount),
            "restore binding mismatch"
        );
        ensure!(
            o.message.amount == 0.into() || o.message.amount == s.amount,
            "restore amount mismatch"
        );
        selected.push(o.clone());
    }
    Ok((selected, r.signatures))
}
async fn unblind(
    home: &Path,
    url: &str,
    out: &[Output],
    sigs: Vec<BlindSignature>,
) -> Result<Proofs> {
    ensure!(out.len() == sigs.len(), "signature count mismatch");
    if out.is_empty() {
        return Ok(vec![]);
    }
    let w = wallet(home, url).await?;
    let keys = crate::wallet::bounded_for(url, w.load_keyset_keys(out[0].message.keyset_id))
        .await
        .context("CDK wallet request not answered")??;
    let proofs = cdk::dhke::construct_proofs(
        sigs,
        out.iter()
            .map(|o| o.r.parse())
            .collect::<std::result::Result<Vec<SecretKey>, _>>()?,
        out.iter().map(|o| o.secret.clone()).collect(),
        &keys,
    )?;
    ensure!(
        proofs.iter().all(|p| p.dleq.is_some()),
        "change requires DLEQ"
    );
    crate::wallet::bounded_for(
        url,
        w.verify_token_dleq(&Token::new(
            url.parse()?,
            proofs.clone(),
            None,
            CurrencyUnit::Sat,
        )),
    )
    .await
    .context("CDK wallet request not answered")??;
    Ok(proofs)
}
async fn credit(
    home: &Path,
    url: &str,
    proofs: &Proofs,
    inputs: &Proofs,
    operation: &str,
) -> Result<()> {
    if !proofs.is_empty() {
        mint::unspent(url, proofs).await?;
    }
    let rows = proofs
        .iter()
        .map(|p| {
            Ok(ProofInfo::new_with_operations(
                p.clone(),
                url.parse()?,
                State::Reserved,
                CurrencyUnit::Sat,
                Some(operation.parse()?),
                Some(operation.parse()?),
            )?)
        })
        .collect::<Result<Vec<_>>>()?;
    // Under the selection lock: existing rows keep their owner; inputs are dropped only while
    // this funding/withdrawal still owns them.
    crate::wallet::credit(
        home,
        url,
        rows,
        &inputs.ys()?,
        crate::wallet::InputOwner::Op(operation.parse()?),
    )
    .await?;
    Ok(())
}
#[derive(Clone, Serialize, Deserialize)]
pub struct Funding {
    pub id: String,
    pub mint: String,
    pub amount: u64,
    pub quote: Option<String>,
    pub invoice: Option<String>,
    pub done: bool,
    #[serde(default)]
    pub expired_unpaid: bool,
    quote_key: String,
    outputs: Vec<Output>,
    result: Option<Proofs>,
    /// The wallet operation id the issued proofs are credited and released under. Never the
    /// client-chosen `id` (a lookup key only): a pasted send/withdrawal/swap id must not name
    /// another operation's reservation. `None` only on rows from before it existed, which used
    /// `id` (always a fresh v4 then).
    #[serde(default)]
    op: Option<String>,
}
impl Funding {
    fn op(&self) -> &str {
        self.op.as_deref().unwrap_or(&self.id)
    }
}
pub async fn fund(home: &Path, j: &Journal, url: &str, amount: u64) -> Result<Funding> {
    fund_with_id(home, j, url, amount, &uuid::Uuid::new_v4().to_string()).await
}
/// [`fund`] under an explicit funding id (a UUID the client chose and printed first). The same
/// id again returns that journaled funding (same quote and invoice; nothing new is charged), so a
/// retry after a lost reply never makes a second funding intent. The id must name the same mint
/// and amount. It is only the lookup key: the wallet operation id is a fresh UUID of its own.
/// A row whose quote reply was lost (`quote: None`: no invoice was ever shown, the cap is
/// already charged) gets its quote now, under that same row and NUT-20 key.
pub async fn fund_with_id(
    home: &Path,
    j: &Journal,
    url: &str,
    amount: u64,
    id: &str,
) -> Result<Funding> {
    let id = uuid::Uuid::parse_str(id)
        .context("funding id must be a UUID")?
        .to_string();
    if let Some(mut f) = j.get::<Funding>("funding", &id).await? {
        ensure!(
            f.mint == url && f.amount == amount,
            "funding id {id} belongs to another mint or amount"
        );
        if f.quote.is_none() {
            // No quote yet, so nothing was credited: a row from before `op` existed gets its own.
            if f.op.is_none() {
                f.op = Some(uuid::Uuid::new_v4().to_string());
            }
            crate::Asset::new(url)?.fence()?;
            crate::transport::require_http(url, "fund")?;
            crate::wallet::preflight_for(url, Some("fund")).await?;
            quote(j, &mut f).await?;
        } else if !f.done && !f.expired_unpaid {
            // The first run journals the quote BEFORE checking it, so a re-run checks it again:
            // an invoice that failed the checks is never shown (review of #1157 round 2, M-A).
            crate::Asset::new(url)?.fence()?;
            crate::transport::require_http(url, "fund")?;
            let refused = |e: anyhow::Error| {
                e.context(format!(
                    "funding {id}: the mint's quote failed its checks; do not pay its invoice \
                     (nothing beyond the cap reservation was charged)"
                ))
            };
            invoice_matches(&f).map_err(refused)?;
            let quote = f.quote.clone().unwrap_or_default();
            let q: serde_json::Value = get(url, "mint/quote/bolt11", &quote).await?;
            ensure!(q["quote"].as_str() == Some(&quote), "fund quote mismatch");
            key_matches(&f, q["pubkey"].as_str()).map_err(refused)?;
        }
        return Ok(f);
    }
    crate::Asset::new(url)?.fence()?;
    // Before ANY journal intent: a nostr:// credits mint has no NUT-04/NUT-20 to fund through.
    crate::transport::require_http(url, "fund")?;
    ensure!(amount > 0, "amount must be at least 1 sat");
    ensure!(amount <= crate::real_money::CAP, "funding cap exceeded");
    let (funded, received) = crate::receive::cap_used(j, url).await?;
    let total = funded.checked_add(received).context("funding overflow")?;
    if !total
        .checked_add(amount)
        .is_some_and(|n| n <= crate::real_money::CAP)
    {
        if received > 0 {
            anyhow::bail!(
                "cumulative funding and receives exceed 100,000 sats for this mint \
                 ({received} sats held by receives, gross, including unresolved or quarantined)"
            );
        }
        anyhow::bail!("cumulative funding exceeds 100,000 sats");
    }
    crate::wallet::preflight_for(url, Some("fund")).await?;
    let mut f = Funding {
        id,
        mint: url.into(),
        amount,
        quote: None,
        invoice: None,
        done: false,
        expired_unpaid: false,
        quote_key: hex::encode(SecretKey::generate().to_secret_bytes()),
        outputs: vec![],
        result: None,
        op: Some(uuid::Uuid::new_v4().to_string()),
    };
    // Charge the cap BEFORE creating a quote. A lost quote reply remains charged; the same id
    // again creates the quote under this row.
    j.put("funding", &f.id, &f).await?;
    quote(j, &mut f).await?;
    let _ = home;
    Ok(f)
}
/// Create the NUT-20-bound quote for a journaled funding intent, journal it, then check it.
async fn quote(j: &Journal, f: &mut Funding) -> Result<()> {
    let (url, amount) = (f.mint.clone(), f.amount);
    let url = url.as_str();
    let q: serde_json::Value = mint::rpc(
        url,
        "mint/quote/bolt11",
        &serde_json::json!({"amount":amount,"unit":"sat","pubkey":f.quote_key.parse::<SecretKey>()?.public_key()}),
    )
    .await?;
    f.quote = Some(q["quote"].as_str().context("missing quote")?.into());
    f.invoice = Some(q["request"].as_str().context("missing invoice")?.into());
    j.put("funding", &f.id, &*f).await?;
    key_matches(f, q["pubkey"].as_str())?;
    invoice_matches(f)?;
    j.put("funding", &f.id, &*f).await?;
    Ok(())
}
/// The mint bound the quote to this funding's NUT-20 key.
fn key_matches(f: &Funding, pubkey: Option<&str>) -> Result<()> {
    ensure!(
        pubkey
            == Some(
                f.quote_key
                    .parse::<SecretKey>()?
                    .public_key()
                    .to_string()
                    .as_str()
            ),
        "mint did not bind funding quote to NUT-20 key"
    );
    Ok(())
}
/// The journaled invoice is for exactly this funding's amount.
fn invoice_matches(f: &Funding) -> Result<()> {
    let invoice_check = MeltQuoteBolt11Request {
        request: f
            .invoice
            .as_ref()
            .context("missing funding invoice")?
            .parse()?,
        unit: CurrencyUnit::Sat,
        options: None,
    };
    ensure!(
        invoice_check.request.amount_milli_satoshis() == f.amount.checked_mul(1000),
        "funding invoice amount mismatch"
    );
    Ok(())
}
async fn get<T: serde::de::DeserializeOwned>(url: &str, path: &str, id: &str) -> Result<T> {
    crate::Asset::new(url)?.fence()?;
    crate::transport::require_http(url, "quote status")?;
    let mut endpoint = url::Url::parse(&format!("{url}/v1/{path}/"))?;
    endpoint
        .path_segments_mut()
        .map_err(|_| anyhow::anyhow!("invalid endpoint"))?
        .pop_if_empty()
        .push(id);
    let request = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(std::time::Duration::from_secs(20))
        .build()?
        .get(endpoint);
    Ok(crate::backoff::send(url, request)
        .await?
        .error_for_status()?
        .json()
        .await?)
}
/// `fund` polls its quote this many times, [`fund_poll`] apart.
pub const FUND_POLLS: u32 = 6;
/// Interval between `fund` quote polls: 5 s (1 s on loopback test mints).
pub fn fund_poll(mint: &str) -> std::time::Duration {
    std::time::Duration::from_secs(if crate::transport::loopback_only(mint) {
        1
    } else {
        5
    })
}
pub async fn resume_fund(home: &Path, j: &Journal, f: &mut Funding) -> Result<()> {
    if f.done {
        crate::wallet::release(home, &f.mint, &f.op().parse()?).await?;
        return Ok(());
    }
    let id = f
        .quote
        .as_ref()
        .context("quote reply lost; funding intent retained against cap")?;
    let q: serde_json::Value = get(&f.mint, "mint/quote/bolt11", id).await?;
    ensure!(q["quote"].as_str() == Some(id), "fund quote mismatch");
    ensure!(
        q["pubkey"].as_str() == Some(&f.quote_key.parse::<SecretKey>()?.public_key().to_string()),
        "fund quote ownership changed"
    );
    if q["state"] == "UNPAID" {
        if q["expiry"]
            .as_u64()
            .is_some_and(|exp| cdk::util::unix_time() > exp.saturating_add(60))
        {
            f.expired_unpaid = true;
            j.put("funding", &f.id, f).await?;
        }
        return Ok(());
    }
    f.expired_unpaid = false;
    ensure!(
        q["state"] == "PAID" || q["state"] == "ISSUED",
        "unknown funding state"
    );
    if f.outputs.is_empty() {
        ensure!(
            q["state"] == "PAID",
            "issued quote without recorded outputs"
        );
        let w = wallet(home, &f.mint).await?;
        crate::wallet::bounded_for(&f.mint, w.refresh_keysets())
            .await
            .context("CDK wallet request not answered")??;
        let k = crate::wallet::bounded_for(&f.mint, w.lowest_fee_active_keyset())
            .await
            .context("CDK wallet request not answered")??;
        let fees = crate::wallet::bounded_for(&f.mint, w.get_keyset_fees_and_amounts_by_id(k.id))
            .await
            .context("CDK wallet request not answered")??;
        f.outputs = outputs(PreMintSecrets::random(
            k.id,
            f.amount.into(),
            &SplitTarget::default(),
            &fees,
        )?);
        j.put("funding", &f.id, f).await?;
    }
    if f.result.is_none() {
        let (out, mut sigs) = restore(&f.mint, &f.outputs).await?;
        let selected = if out.is_empty() {
            ensure!(q["state"] == "PAID", "issued outputs not yet restored");
            // Issuing an already-paid quote adds no new exposure. Keyset and DLEQ checks remain.
            let mut request = MintRequest {
                quote: id.clone(),
                outputs: f.outputs.iter().map(|o| o.message.clone()).collect(),
                signature: None,
            };
            request.sign(&f.quote_key.parse()?)?;
            let r: MintResponse = mint::rpc(&f.mint, "mint/bolt11", &request).await?;
            sigs = r.signatures;
            f.outputs.clone()
        } else {
            out
        };
        ensure!(selected.len() == f.outputs.len(), "partial funding restore");
        let p = unblind(home, &f.mint, &selected, sigs).await?;
        ensure!(
            u64::from(p.total_amount()?) == f.amount,
            "funding amount mismatch"
        );
        f.result = Some(p);
        j.put("funding", &f.id, f).await?;
    }
    credit(
        home,
        &f.mint,
        f.result.as_ref().context("missing funding result")?,
        &vec![],
        f.op(),
    )
    .await?;
    f.done = true;
    j.put("funding", &f.id, f).await?;
    crate::wallet::release(home, &f.mint, &f.op().parse()?).await?;
    Ok(())
}

#[derive(Clone, Serialize, Deserialize, PartialEq, Eq, Debug)]
#[serde(rename_all = "snake_case")]
pub enum MeltState {
    QuoteCreated,
    Refused,
    RequestSent,
    Pending,
    PaidChangeUnreconciled,
    Done,
    UnpaidReleased,
}
#[derive(Clone, Serialize, Deserialize)]
pub struct Withdrawal {
    pub id: String,
    pub mint: String,
    invoice: String,
    pub state: MeltState,
    quote: Option<MeltQuoteBolt11Response<String>>,
    #[serde(default)]
    pub max_debit: Option<u64>,
    pub input_fee: u64,
    inputs: Proofs,
    outputs: Vec<Output>,
    // Completed replies authorize UNPAID release; PAID alone never proves zero change.
    final_reply: bool,
    seen_pending: bool,
    result: Option<Proofs>,
    pub change: Option<u64>,
}
impl Withdrawal {
    /// Journaled inputs (selection exclusion for other wallet operations).
    pub(crate) fn inputs(&self) -> &Proofs {
        &self.inputs
    }
    pub fn terminal(&self) -> bool {
        matches!(
            self.state,
            MeltState::Done | MeltState::UnpaidReleased | MeltState::Refused
        )
    }
}
/// True when a withdrawal for this invoice's payment hash was SUBMITTED (past
/// QuoteCreated) and is not yet terminal. Such a record is unresolved work, never a
/// refusal, even if the command that drove it returned an error.
pub async fn submitted_unresolved(j: &Journal, invoice: &str) -> Result<bool> {
    // An unparsable invoice never created a record: that is a plain command error.
    let Ok(parsed) = invoice.parse::<cashu::Bolt11Invoice>() else {
        return Ok(false);
    };
    let hash = parsed.payment_hash().to_owned();
    for a in j.all::<Withdrawal>("withdrawal").await? {
        let Ok(prior) = a.invoice.parse::<cashu::Bolt11Invoice>() else {
            continue;
        };
        if *prior.payment_hash() == hash && a.state != MeltState::QuoteCreated && !a.terminal() {
            return Ok(true);
        }
    }
    Ok(false)
}
pub async fn withdraw(home: &Path, j: &Journal, url: &str, invoice: &str) -> Result<Withdrawal> {
    withdraw_bounded(home, j, url, invoice, None).await
}
pub async fn withdraw_bounded(
    home: &Path,
    j: &Journal,
    url: &str,
    invoice: &str,
    max_debit: Option<u64>,
) -> Result<Withdrawal> {
    let canonical = crate::Asset::new(url)?;
    canonical.fence()?;
    // Before ANY journal intent (including dedupe updates): no NUT-05 melt on a nostr:// mint.
    crate::transport::require_http(&canonical.mint_url, "withdraw")?;
    let url = canonical.mint_url.as_str();
    let req = MeltQuoteBolt11Request {
        request: invoice.parse()?,
        unit: CurrencyUnit::Sat,
        options: None,
    };
    let invoice = req.request.to_string();
    // The payment hash identifies the obligation across case variants AND mints.
    for mut a in j.all::<Withdrawal>("withdrawal").await? {
        let prior = MeltQuoteBolt11Request {
            request: a.invoice.parse()?,
            unit: CurrencyUnit::Sat,
            options: None,
        };
        if prior.request.payment_hash() == req.request.payment_hash()
            && a.state != MeltState::Refused
        {
            ensure!(
                a.mint == url,
                "invoice already authorized on another mint; resume the original mint"
            );
            if let Some(limit) = max_debit {
                a.max_debit = Some(a.max_debit.map_or(limit, |old| old.min(limit)));
                if a.state != MeltState::QuoteCreated {
                    let q = a.quote.as_ref().context("missing quote")?;
                    ensure!(
                        u64::from(q.amount) + a.input_fee + u64::from(q.fee_reserve) <= limit,
                        "existing authorization exceeds max-debit; it may already be paying"
                    );
                }
                j.put("withdrawal", &a.id, &a).await?;
            }
            resume_withdraw_inner(home, j, &mut a, true).await?;
            return Ok(a);
        }
    }
    // A new authorization only: before any mint request, reservation or journal entry.
    check_invoice(&req.request, cdk::util::unix_time())?;
    let amount = req
        .request
        .amount_milli_satoshis()
        .context("amountless invoices refused")?
        .div_ceil(1000);
    ensure!(amount > 0, "invoice amount must be at least 1 sat");
    ensure!(
        amount <= crate::real_money::CAP,
        "withdrawal exceeds 100,000-sat invoice cap"
    );
    let mut a = Withdrawal {
        id: uuid::Uuid::new_v4().to_string(),
        mint: url.into(),
        invoice: invoice.clone(),
        state: MeltState::QuoteCreated,
        quote: None,
        max_debit,
        input_fee: 0,
        inputs: vec![],
        outputs: vec![],
        final_reply: false,
        seen_pending: false,
        result: None,
        change: None,
    };
    j.put("withdrawal", &a.id, &a).await?;
    let validated: Result<MeltQuoteBolt11Response<String>> = async {
        crate::wallet::preflight_for(url, Some("withdraw")).await?;
        let mut q: MeltQuoteBolt11Response<String> =
            mint::rpc(url, "melt/quote/bolt11", &req).await?;
        ensure!(
            u64::from(q.amount) == amount && q.state == MeltQuoteState::Unpaid,
            "invalid initial melt quote"
        );
        ensure!(
            q.request.as_ref().is_none_or(|v| v == &invoice)
                && q.unit.as_ref().is_none_or(|v| *v == CurrencyUnit::Sat),
            "quote invoice/unit mismatch"
        );
        ensure!(
            u64::from(q.fee_reserve) <= reserve_ceiling(amount),
            "withdrawal reserve exceeds max(32 sat, 2%) ceiling"
        );
        ensure!(
            q.expiry > cdk::util::unix_time().saturating_add(60),
            "melt quote needs more than 60 seconds before expiry"
        );
        q.payment_preimage = None;
        Ok(q)
    }
    .await;
    match validated {
        Ok(q) => {
            a.quote = Some(q);
            j.put("withdrawal", &a.id, &a).await?;
        }
        Err(error) => {
            // No spend authorization or reservation exists, including on a lost quote reply.
            a.state = MeltState::Refused;
            j.put("withdrawal", &a.id, &a).await?;
            return Err(error);
        }
    }
    resume_withdraw_inner(home, j, &mut a, true).await?;
    Ok(a)
}
/// An invoice this tool would never get paid: refused before any quote or journal entry.
pub const INVOICE_EXPIRY_MARGIN_SECS: u64 = 30;
pub fn check_invoice(invoice: &cashu::Bolt11Invoice, now: u64) -> Result<()> {
    use cashu::lightning_invoice::Currency;
    let network = match invoice.currency() {
        Currency::Bitcoin => None,
        Currency::BitcoinTestnet => Some("testnet"),
        Currency::Regtest => Some("regtest"),
        Currency::Simnet => Some("simnet"),
        Currency::Signet => Some("signet"),
    };
    if let Some(network) = network {
        anyhow::bail!(
            "invoice is for {network}; this mint pays Bitcoin mainnet invoices; nothing was \
             journaled or sent"
        );
    }
    let expires = invoice.expires_at().map_or(u64::MAX, |t| t.as_secs());
    let at = nostr_sdk::Timestamp::from(expires).to_human_datetime();
    ensure!(
        expires > now,
        "invoice expired at {at}; nothing was journaled or sent"
    );
    ensure!(
        expires > now.saturating_add(INVOICE_EXPIRY_MARGIN_SECS),
        "invoice expires at {at}, within {INVOICE_EXPIRY_MARGIN_SECS} s; nothing was \
         journaled or sent"
    );
    Ok(())
}
pub fn reserve_ceiling(amount: u64) -> u64 {
    32.max(amount.div_ceil(50))
}

async fn prepare_withdraw(home: &Path, j: &Journal, a: &mut Withdrawal) -> Result<()> {
    if !a.inputs.is_empty() {
        return Ok(());
    }
    let q = a
        .quote
        .as_ref()
        .context("melt quote reply lost; no inputs reserved")?;
    ensure!(
        q.expiry > cdk::util::unix_time().saturating_add(60),
        "melt quote expired before submission"
    );
    // Review r6 H1: the shared mint payment gate, before any proof is chosen.
    crate::wallet::payment_gate(home, &a.mint).await?;
    let w = wallet(home, &a.mint).await?;
    crate::wallet::bounded_for(&a.mint, w.refresh_keysets())
        .await
        .context("CDK wallet request not answered")??;
    let k = crate::wallet::bounded_for(&a.mint, w.lowest_fee_active_keyset())
        .await
        .context("CDK wallet request not answered")??;
    let db = database(home, &a.mint).await?;
    let mut available = db
        .get_proofs(
            Some(a.mint.parse()?),
            Some(CurrencyUnit::Sat),
            Some(vec![State::Unspent]),
            None,
        )
        .await?;
    available.retain(|p| p.used_by_operation.is_none() && p.spending_condition.is_none());
    available.sort_by_key(|p| p.proof.amount);
    let mut input = vec![];
    for p in available {
        input.push(p.proof);
        let total = u64::from(input.total_amount()?);
        let input_fee = u64::from(
            crate::wallet::bounded_for(&a.mint, w.get_proofs_fee(&input))
                .await
                .context("CDK wallet request not answered")??
                .total,
        );
        let net_required = u64::from(q.amount)
            .checked_add(input_fee)
            .context("melt amount overflow")?;
        let required = net_required
            .checked_add(u64::from(q.fee_reserve))
            .context("melt reserve overflow")?;
        let provably_no_change = total == net_required;
        // Require positive change even if the entire reserve is spent, unless
        // arithmetic alone proves none can exist. A fee-reserve-equals-change
        // zero result cannot be distinguished from delayed mint finalization.
        if total >= required && (total > required || provably_no_change) {
            ensure!(
                a.max_debit.is_none_or(|limit| required <= limit),
                "withdrawal exceeds max-debit"
            );
            ensure!(input.len() <= 128, "too many melt inputs");
            if let Err(error) = mint::unspent(&a.mint, &input).await {
                crate::wallet::refuse_if_taken(home, &a.mint, &input.ys()?).await?;
                return Err(error);
            }
            a.outputs = outputs(PreMintSecrets::blank(
                k.id,
                (total - u64::from(q.amount) - input_fee).into(),
            )?);
            a.input_fee = input_fee;
            // Journal the inputs and reserve them under one selection lock: on a shared home
            // another process may have taken one of them since they were chosen.
            let ys = input.ys()?;
            let sel = crate::wallet::select(home, &a.mint).await?;
            sel.verify_free(&ys).await?;
            a.inputs = input;
            j.put("withdrawal", &a.id, a).await?;
            sel.reserve(&ys, &a.id.parse()?).await?;
            return Ok(());
        }
    }
    anyhow::bail!("insufficient unreserved funds for melt, reserve and provable change")
}
async fn reserve_withdraw(home: &Path, a: &Withdrawal) -> Result<()> {
    crate::wallet::reserve(home, &a.mint, &a.inputs.ys()?, &a.id.parse()?)
        .await
        .map_err(|e| {
            if e.to_string() == "reservation conflict" {
                anyhow::anyhow!("withdraw reservation conflict")
            } else {
                e
            }
        })
}
fn bind(a: &Withdrawal, q: &MeltQuoteBolt11Response<String>) -> Result<()> {
    let old = a.quote.as_ref().context("missing bound quote")?;
    ensure!(
        old.state != MeltQuoteState::Paid || q.state == MeltQuoteState::Paid,
        "paid quote regressed"
    );
    ensure!(
        q.quote == old.quote && q.amount == old.amount && q.fee_reserve == old.fee_reserve,
        "melt quote binding changed"
    );
    ensure!(
        q.request.as_ref().is_none_or(|v| v == &a.invoice)
            && q.unit.as_ref().is_none_or(|v| *v == CurrencyUnit::Sat),
        "melt request binding changed"
    );
    Ok(())
}
async fn submit_melt(
    url: &str,
    request: &MeltRequest<String>,
) -> Result<Option<MeltQuoteBolt11Response<String>>> {
    crate::Asset::new(url)?.fence()?;
    crate::transport::require_http(url, "melt")?;
    let request = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(std::time::Duration::from_secs(mint::RPC_TIMEOUT_SECONDS))
        .build()?
        .post(format!("{url}/v1/melt/bolt11"))
        .json(request);
    // A deferred melt is never sent: RequestSent stays journaled and the identical
    // authorization is replayed (or reconciled by quote GET) on a later pass.
    let response = crate::backoff::send(url, request).await?;
    let status = response.status();
    let body: serde_json::Value = response
        .json()
        .await
        .context("invalid melt response (body withheld)")?;
    if !status.is_success() {
        if status.is_client_error() && body["code"].as_u64().is_some() {
            return Ok(None);
        }
        anyhow::bail!("melt response HTTP {status}; body withheld; intent retained");
    }
    Ok(Some(
        serde_json::from_value(body).context("invalid melt quote response")?,
    ))
}
pub async fn resume_withdraw(home: &Path, j: &Journal, a: &mut Withdrawal) -> Result<()> {
    resume_withdraw_inner(home, j, a, false).await
}
async fn resume_withdraw_inner(
    home: &Path,
    j: &Journal,
    a: &mut Withdrawal,
    explicit: bool,
) -> Result<()> {
    if a.terminal() {
        crate::wallet::release(home, &a.mint, &a.id.parse()?).await?;
        return Ok(());
    }
    crate::Asset::new(&a.mint)?.fence()?;
    if a.state == MeltState::QuoteCreated {
        if a.quote
            .as_ref()
            .is_none_or(|q| q.expiry <= cdk::util::unix_time().saturating_add(60))
        {
            // No POST can have occurred: RequestSent is persisted before that effect.
            // Classify as Refused (never submitted), which dedupe skips, so the same
            // invoice can be retried explicitly with a fresh quote.
            if !a.inputs.is_empty() {
                mint::unspent(&a.mint, &a.inputs).await?;
            }
            a.state = MeltState::Refused;
            j.put("withdrawal", &a.id, a).await?;
            crate::wallet::release(home, &a.mint, &a.id.parse()?).await?;
            return Ok(());
        }
        // Recovery must never turn an unsent failed command into a payment.
        if !explicit {
            return Ok(());
        }
        if let Err(error) = prepare_withdraw(home, j, a).await {
            if a.inputs.is_empty() {
                a.state = MeltState::Refused;
                j.put("withdrawal", &a.id, a).await?;
            }
            return Err(error);
        }
        let q = a.quote.as_ref().context("missing withdrawal quote")?;
        ensure!(
            a.max_debit.is_none_or(|limit| u64::from(q.amount)
                .checked_add(a.input_fee)
                .and_then(|v| v.checked_add(u64::from(q.fee_reserve)))
                .is_some_and(|debit| debit <= limit)),
            "withdrawal exceeds max-debit"
        );
        reserve_withdraw(home, a).await?;
        mint::unspent(&a.mint, &a.inputs).await?;
        ensure!(
            q.expiry > cdk::util::unix_time().saturating_add(60),
            "melt quote expired; reservation retained"
        );
        a.state = MeltState::RequestSent;
        j.put("withdrawal", &a.id, a).await?;
    }
    // RequestSent is already journaled: retry ONLY the identical authorization.
    // GET/restore runs even if the replay fails, so a lost PAID reply can reconcile.
    if a.state == MeltState::RequestSent && !a.final_reply && !a.seen_pending {
        let req = MeltRequest::new(
            a.quote.as_ref().context("missing quote")?.quote.clone(),
            a.inputs.clone(),
            Some(a.outputs.iter().map(|o| o.message.clone()).collect()),
        );
        let reply = submit_melt(&a.mint, &req).await;
        #[cfg(feature = "lab")]
        if std::env::var("TRADE_CRASH_AFTER_MELT").ok().as_deref() == Some("1") {
            std::process::exit(86);
        }
        if let Ok(Some(mut reply)) = reply {
            bind(a, &reply)?;
            a.final_reply = matches!(reply.state, MeltQuoteState::Paid | MeltQuoteState::Unpaid);
            reply.payment_preimage = None;
            if reply.state == MeltQuoteState::Pending {
                a.seen_pending = true;
                a.state = MeltState::Pending;
                a.quote = Some(reply);
                return j.put("withdrawal", &a.id, a).await;
            }
            a.quote = Some(reply);
        } else if matches!(reply, Ok(None)) {
            // A well-formed NUT error is definitive. Release still requires fresh
            // UNPAID and UNSPENT observations, never the error body alone.
            a.final_reply = true;
        } else {
            crate::clock::stamped_eprintln!(
                "withdrawal {}: no definitive melt reply; identical request retained",
                a.id
            );
        }
        j.put("withdrawal", &a.id, a).await?;
    }
    let mut q = get::<MeltQuoteBolt11Response<String>>(
        &a.mint,
        "melt/quote/bolt11",
        &a.quote.as_ref().context("missing quote")?.quote,
    )
    .await?;
    bind(a, &q)?;
    q.payment_preimage = None;
    a.quote = Some(q.clone());
    match q.state {
        MeltQuoteState::Pending => {
            a.state = MeltState::Pending;
            a.seen_pending = true;
        }
        MeltQuoteState::Unpaid if a.final_reply || a.seen_pending => {
            // No inference from a status snapshot while a timed-out POST may still arrive.
            mint::unspent(&a.mint, &a.inputs).await?;
            // Journal terminal status before release so a crash cannot leave an
            // old failure trying to re-check proofs spent by a subsequent trade.
            a.state = MeltState::UnpaidReleased;
        }
        MeltQuoteState::Paid => {
            a.state = MeltState::PaidChangeUnreconciled;
            j.put("withdrawal", &a.id, a).await?;
            if a.result.is_none() {
                let (out, sigs) = restore(&a.mint, &a.outputs).await?;
                let advertised = q.change.as_deref().unwrap_or_default();
                // CDK commits PAID before its change transaction. Empty polling evidence
                // is NOT finality. Keep it non-terminal even after repeated empty restores.
                ensure!(
                    !advertised.is_empty()
                        || u64::from(a.inputs.total_amount()?) == u64::from(q.amount) + a.input_fee,
                    "paid but zero change not proven; journal retained"
                );
                ensure!(
                    advertised.len() == sigs.len() && advertised.iter().all(|s| sigs.contains(s)),
                    "change restore incomplete"
                );
                let proofs = unblind(home, &a.mint, &out, sigs).await?;
                let change = u64::from(proofs.total_amount()?);
                let available =
                    u64::from(a.inputs.total_amount()?) - u64::from(q.amount) - a.input_fee;
                ensure!(
                    change <= available && available - change <= u64::from(q.fee_reserve),
                    "change outside bound; cannot account for melt"
                );
                a.change = Some(change);
                a.result = Some(proofs);
                j.put("withdrawal", &a.id, a).await?;
            }
            ensure!(
                mint::states(&a.mint, &a.inputs)
                    .await?
                    .states
                    .iter()
                    .all(|s| s.state == State::Spent),
                "paid melt has unspent or pending inputs"
            );
            credit(
                home,
                &a.mint,
                a.result.as_ref().context("missing withdrawal change")?,
                &a.inputs,
                &a.id,
            )
            .await?;
            a.state = MeltState::Done;
        }
        _ => {} // Unknown, failed, or ambiguous UNPAID: preserve all reservations.
    }
    j.put("withdrawal", &a.id, a).await?;
    if a.terminal() {
        crate::wallet::release(home, &a.mint, &a.id.parse()?).await?;
    }
    Ok(())
}
pub async fn recover(home: &Path, j: &Journal) -> Result<bool> {
    recover_for(home, j, None).await
}
/// [`recover`] as the explicit `recover` command runs it: also re-polls fundings flagged
/// `expired_unpaid`, so an invoice paid after the flag is still issued. `trade fund --quote` was
/// that resume path before money in moved to `maxplayer wallet`; serve's ticks never re-poll them.
pub async fn recover_explicit(home: &Path, j: &Journal) -> Result<bool> {
    recover_fundings(home, j, None, true).await
}
/// Every mint with wallet work [`recover_for`] would visit (one serve unit each).
pub async fn recovery_mints(j: &Journal) -> Result<std::collections::BTreeSet<String>> {
    let mut mints = std::collections::BTreeSet::new();
    for f in j.all::<Funding>("funding").await? {
        if !f.expired_unpaid {
            mints.insert(f.mint);
        }
    }
    for a in j.all::<Withdrawal>("withdrawal").await? {
        mints.insert(a.mint);
    }
    for r in j.all::<crate::receive::Receipt>("receive").await? {
        mints.insert(r.mint);
    }
    for r in j.all::<crate::send::SendAttempt>("send").await? {
        mints.insert(r.mint);
    }
    Ok(mints)
}
/// [`recover`] limited to one mint's funding, withdrawal, receive and send items (`None`: all).
/// Items of one mint touch only that mint's wallet database and their own journal rows.
pub async fn recover_for(home: &Path, j: &Journal, mint: Option<&str>) -> Result<bool> {
    recover_fundings(home, j, mint, false).await
}
/// [`recover_for`]; `expired` also re-polls fundings flagged `expired_unpaid` ([`recover_explicit`]).
pub async fn recover_fundings(
    home: &Path,
    j: &Journal,
    mint: Option<&str>,
    expired: bool,
) -> Result<bool> {
    let mut failed = false;
    let other = |m: &str| mint.is_some_and(|x| x != m);
    for mut f in j.all::<Funding>("funding").await? {
        if (f.expired_unpaid && !expired) || other(&f.mint) {
            continue;
        }
        if !crate::backoff::ready(&f.id, &[&f.mint], None).await {
            failed = true;
            continue;
        }
        let item = tokio::time::timeout(
            std::time::Duration::from_secs(120),
            resume_fund(home, j, &mut f),
        )
        .await;
        if !matches!(item, Ok(Ok(()))) {
            failed = true;
            crate::clock::stamped_eprintln!(
                "funding {}: recovery deferred ({}); authorization retained",
                f.id,
                crate::deferral_reason(&item, 120)
            );
        }
    }
    for mut a in j.all::<Withdrawal>("withdrawal").await? {
        if other(&a.mint) {
            continue;
        }
        if !a.terminal() && !crate::backoff::ready(&a.id, &[&a.mint], None).await {
            failed = true;
            continue;
        }
        let item = tokio::time::timeout(
            std::time::Duration::from_secs(120),
            resume_withdraw(home, j, &mut a),
        )
        .await;
        if !matches!(item, Ok(Ok(()))) {
            failed = true;
            crate::clock::stamped_eprintln!(
                "withdrawal {}: recovery deferred ({}); authorization retained",
                a.id,
                crate::deferral_reason(&item, 120)
            );
        }
    }
    // Receives share the item budget and pass; see receive::RECOVERY_ITEM_SECONDS.
    let receives = crate::receive::recover_for(home, j, mint).await?;
    let sends = crate::send::recover_for(home, j, mint).await?;
    Ok(pending(j).await? || failed || receives || sends)
}

pub async fn pending(j: &Journal) -> Result<bool> {
    Ok(j.all::<Funding>("funding")
        .await?
        .iter()
        .any(|f| !f.done && !f.expired_unpaid)
        || j.all::<Withdrawal>("withdrawal")
            .await?
            .iter()
            .any(|a| !a.terminal())
        || crate::receive::pending(j).await?
        || crate::send::pending(j).await?)
}

impl Withdrawal {
    /// Public accounting view. Never serialize the recovery record to logs.
    pub fn summary(&self) -> serde_json::Value {
        let input = self.inputs.iter().map(|p| u64::from(p.amount)).sum::<u64>();
        let amount = self.quote.as_ref().map(|q| u64::from(q.amount));
        let fee = if self.state == MeltState::Done {
            amount
                .and_then(|n| input.checked_sub(n))
                .and_then(|n| n.checked_sub(self.input_fee))
                .and_then(|n| n.checked_sub(self.change?))
        } else {
            None
        };
        serde_json::json!({"withdrawal":self.id,"mint":self.mint,"state":self.state,
            "quote":self.quote.as_ref().map(|q| &q.quote), "amount":amount,
            "fee_reserve":self.quote.as_ref().map(|q| u64::from(q.fee_reserve)),
            "max_debit":self.max_debit,"input_total":input,"mint_fee":self.input_fee,"change":self.change,"lightning_fee":fee})
    }
}
