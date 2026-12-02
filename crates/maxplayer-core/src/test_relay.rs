//! Test-only: start a `nostr_relay_builder` [`LocalRelay`] that is actually listening.
//!
//! nostr-relay-builder 0.44.1 picks a relay's port by drawing a random port in 1024..=65535, binding
//! it once to see that it is free, releasing it, and binding it again in `run`. Anything can take
//! the port in between: another test's relay drawing the same port, or an outgoing connection
//! handed it as its ephemeral source port. Then `run` fails with
//! `relay run: IO(Os { code: 98, kind: AddrInUse, .. })` (#363; main CI 1 Dec,
//! `seller_node::run::tests::a_dropped_raced_review_rearms_the_redrive`). The port is fixed for the
//! life of a `LocalRelay`, so the only recovery is a fresh one: that is what [`start`] does, for
//! that error only.

use nostr_relay_builder::prelude::{LocalRelay, RelayBuilder};

/// How many fresh relays [`start`] tries before giving up.
const ATTEMPTS: usize = 8;

/// A running relay built by `builder`, retried with a fresh relay (and port) on `AddrInUse`.
/// Any other error panics, as the `relay.run().await.expect(..)` it replaces did.
pub(crate) async fn start(builder: impl Fn() -> RelayBuilder) -> LocalRelay {
    for attempt in 1..=ATTEMPTS {
        let relay = LocalRelay::new(builder());
        match relay.run().await {
            Ok(()) => return relay,
            Err(nostr_relay_builder::Error::IO(error))
                if error.kind() == std::io::ErrorKind::AddrInUse && attempt < ATTEMPTS => {}
            Err(error) => panic!("relay run: {error}"),
        }
    }
    unreachable!("the last attempt returns or panics")
}

/// [`start`] with the default builder.
pub(crate) async fn start_default() -> LocalRelay {
    start(RelayBuilder::default).await
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use nostr_relay_builder::prelude::{LocalRelay, RelayBuilder};

    /// The race, made certain: the first relay is built on a port this test is already listening
    /// on, the way a port taken between the dependency's probe and its bind would be. A plain
    /// `LocalRelay` fails exactly as CI did; `start` builds a fresh relay and is listening.
    #[tokio::test]
    async fn a_relay_whose_port_was_taken_is_replaced_by_a_fresh_one() {
        let taken = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = taken.local_addr().unwrap().port();

        let plain = LocalRelay::new(RelayBuilder::default().port(port));
        match plain.run().await {
            Err(nostr_relay_builder::Error::IO(error)) => {
                assert_eq!(error.kind(), std::io::ErrorKind::AddrInUse, "{error}")
            }
            other => panic!("a relay on a taken port must fail with AddrInUse: {other:?}"),
        }

        let built = AtomicUsize::new(0);
        let relay = super::start(|| match built.fetch_add(1, Ordering::SeqCst) {
            0 => RelayBuilder::default().port(port),
            _ => RelayBuilder::default(),
        })
        .await;
        assert_eq!(
            built.load(Ordering::SeqCst),
            2,
            "one retry, with a fresh relay"
        );
        let url = relay.url().await.to_string();
        assert!(
            !url.ends_with(&format!(":{port}")),
            "the fresh relay has its own port: {url}"
        );
        let addr = url.trim_start_matches("ws://").trim_end_matches('/');
        tokio::net::TcpStream::connect(addr)
            .await
            .expect("the fresh relay is listening");
        relay.shutdown();
    }
}
