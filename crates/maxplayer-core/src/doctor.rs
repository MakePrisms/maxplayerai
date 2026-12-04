//! Network-probe primitives for the `maxplayer doctor` seller self-check.
//!
//! The CLI orchestration + human output lives in the `maxplayer` binary crate (`maxplayer doctor`); the
//! network probes live here because their clients — the relay client (nostr-sdk) and the mint
//! client (cdk) — are `maxplayer-core` dependencies the binary crate does not carry.
//!
//! Diagnostic only: nothing here touches the pay gate, the journal, or the receipt bind.

use std::time::Duration;

/// Result of [`probe_relay`]: how the relay handshake resolved.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RelayProbe {
    /// Connected and the relay completed the NIP-42 AUTH handshake.
    Authenticated,
    /// Connected, but the relay issued no NIP-42 challenge within the window. Non-fatal — mirrors
    /// the daemon's `NoChallenge`: `automatic_authentication` stays on, so a relay that challenges
    /// on the first REQ still authenticates the live daemon.
    ConnectedNoChallenge,
}

/// Prefix of a [`probe_relay`] error for a socket that never opened (refused, DNS, TLS, timeout,
/// or the host's 503 during announced maintenance).
pub const RELAY_PROBE_UNREACHABLE: &str = "could not connect: ";
/// [`probe_relay`] error for a socket the relay closed before NIP-42 finished.
pub const RELAY_PROBE_SHUTDOWN: &str = "relay shut down before NIP-42 authentication";

/// Whether a [`probe_relay`] error means the relay could not be reached at all, as opposed to a
/// local key/URL problem or a sign-in the relay refused. Only an unreachable relay can be explained
/// by announced maintenance: a refused sign-in during a window is still this seat's to fix.
pub fn relay_probe_unreachable(error: &str) -> bool {
    error.starts_with(RELAY_PROBE_UNREACHABLE) || error == RELAY_PROBE_SHUTDOWN
}

/// Connect to `relay_url` with the seller key and wait out the NIP-42 auth handshake — the same
/// connect+auth sequence the seller daemon runs at boot, so a PASS here means the daemon would
/// authenticate too. Returns `Err` on a bad key, an unreachable relay, or an active auth rejection.
pub async fn probe_relay(
    relay_url: &str,
    secret_key_hex: &str,
    timeout: Duration,
) -> Result<RelayProbe, String> {
    use nostr_sdk::pool::RelayNotification;
    use nostr_sdk::prelude::{Keys, RelayUrl};

    let keys = Keys::parse(secret_key_hex).map_err(|error| format!("key parse: {error}"))?;
    let client = crate::relay_transport::client(keys);
    // Seller receive depends on this; match the daemon so the probe exercises the same path.
    client.automatic_authentication(true);
    client
        .add_relay(relay_url)
        .await
        .map_err(|error| format!("add relay: {error}"))?;

    let parsed = RelayUrl::parse(relay_url).map_err(|error| format!("parse relay url: {error}"))?;
    let relay = client
        .relays()
        .await
        .get(&parsed)
        .cloned()
        .ok_or_else(|| "relay missing after add_relay".to_string())?;

    // Subscribe BEFORE connect — `Authenticated` is not re-emitted (daemon invariant).
    let mut notifications = relay.notifications();
    relay
        .try_connect(timeout)
        .await
        .map_err(|error| format!("{RELAY_PROBE_UNREACHABLE}{error}"))?;

    let auth = tokio::time::timeout(timeout, async {
        let mut sign_in = crate::relay_auth::SignInState::default();
        loop {
            let notification = notifications.recv().await;
            // #1228: buzz refuses an unregistered key and closes the socket without the SDK ever
            // reporting `AuthenticationFailed`; without this the probe read "no challenge" (pass).
            if let Ok(notification) = &notification
                && let Some(refusal) = sign_in.observe(notification)
                && matches!(notification, RelayNotification::RelayStatus { .. })
            {
                return Err(crate::relay_refusal::with_hint(format!(
                    "NIP-42 sign-in refused: {refusal}"
                )));
            }
            match notification {
                Ok(RelayNotification::Authenticated) => return Ok(RelayProbe::Authenticated),
                Ok(RelayNotification::AuthenticationFailed) => {
                    // #1228: name the relay's own refusal when it sent one (already fed to
                    // `sign_in` above), so a ban is not told to link the key.
                    let base =
                        "NIP-42 authentication failed (required for kind-1059 p-gated receive)";
                    return Err(match sign_in.refusal() {
                        Some(refusal) if refusal != "authentication failed" => {
                            crate::relay_refusal::with_hint(format!("{base}: {refusal}"))
                        }
                        _ => crate::relay_refusal::with_hint(base),
                    });
                }
                Ok(RelayNotification::Shutdown) => {
                    return Err(RELAY_PROBE_SHUTDOWN.to_string());
                }
                Ok(_) => {}
                Err(_) => {
                    return Err("relay notification channel closed before auth".to_string());
                }
            }
        }
    })
    .await;

    let outcome = auth.unwrap_or(Ok(RelayProbe::ConnectedNoChallenge));
    client.disconnect().await;
    outcome
}

/// Fetch the mint's NUT-06 info within `timeout`: `GET {mint_url}/v1/info` for an `https://` mint,
/// the `info` op over `relay_url` (plus the fallback relays) for a `nostr://` mint. `Ok` iff the
/// mint answers a well-formed info document — the same reachability the wallet relies on before
/// any mint op.
/// With `secret_key_hex` a `nostr://` probe signs as that key, like the wallet, so it also proves
/// the key may write to a membership-gated relay.
pub async fn probe_mint(
    mint_url: &str,
    relay_url: &str,
    secret_key_hex: Option<&str>,
    timeout: Duration,
) -> Result<(), String> {
    use std::str::FromStr;

    let url = cashu::MintUrl::from_str(mint_url.trim())
        .map_err(|error| format!("invalid mint url: {error}"))?;
    let identity = secret_key_hex
        .map(nostr_sdk::Keys::parse)
        .transpose()
        .map_err(|error| format!("key parse: {error}"))?;
    let client = crate::nostr_mint::mint_connector_for(&url, relay_url, identity)
        .map_err(|error| format!("invalid mint url: {error}"))?;
    tokio::time::timeout(timeout, client.get_mint_info())
        .await
        .map_err(|_| format!("mint did not respond within {timeout:?}"))?
        .map_err(|error| format!("mint info request failed: {error}"))?;
    Ok(())
}
