//! The wallet keyset reads this workspace depends on, over cdk's metadata cache.
//!
//! cdk 0.18 replaced `refresh_keysets`, `get_mint_keysets`, `fetch_active_keyset`,
//! `get_active_keyset` and `load_keyset_keys` with `Wallet::keysets(policy)`. That call is not a
//! drop-in replacement: with `KeysetLoadPolicy::Refresh` it logs a failed fetch and answers from the
//! cache, so a caller cannot tell a live answer from a stale one. Money paths here refresh right
//! before they build a swap and must stop when the mint did not answer, so [`refresh_keysets`]
//! keeps reporting that failure. It also drops every keyset whose keys are not cached, which would
//! turn a known keyset into an unknown one, so the reads below use the keyset list itself.
//!
//! [`refresh_keysets`]: WalletKeysets::refresh_keysets

use std::future::Future;
use std::sync::Arc;

use cdk::Error;
use cdk::nuts::{Id, KeySetInfo, Keys};
use cdk::wallet::types::KeysetFilter;
use cdk::wallet::{MintMetadata, Wallet};

/// Keyset reads for this wallet's unit. See the module docs for why cdk's own are not used.
pub trait WalletKeysets {
    /// Always fetch from the mint, and return the active keysets. `Err` when the fetch failed, and
    /// also when the mint serves no active keyset for the unit (the fetched data is stored first).
    fn refresh_keysets(&self) -> impl Future<Output = Result<Vec<KeySetInfo>, Error>> + Send;

    /// Keysets from the cache or the wallet database; the mint is asked only when both are empty or
    /// the cache is older than its TTL. `Err` when none match.
    fn get_mint_keysets(
        &self,
        filter: KeysetFilter,
    ) -> impl Future<Output = Result<Vec<KeySetInfo>, Error>> + Send;

    /// The active keyset with the lowest input fee, read as [`Self::get_mint_keysets`] does.
    fn lowest_fee_active_keyset(&self) -> impl Future<Output = Result<KeySetInfo, Error>> + Send;

    /// The mint's public keys for `keyset_id`, read as [`Self::get_mint_keysets`] does.
    fn load_keyset_keys(&self, keyset_id: Id) -> impl Future<Output = Result<Keys, Error>> + Send;
}

async fn cached(wallet: &Wallet) -> Result<Arc<MintMetadata>, Error> {
    wallet
        .metadata_cache
        .load(&wallet.localstore, &wallet.mint_connector())
        .await
}

fn select(
    wallet: &Wallet,
    metadata: &MintMetadata,
    filter: KeysetFilter,
) -> Result<Vec<KeySetInfo>, Error> {
    let keysets: Vec<KeySetInfo> = metadata
        .keysets
        .values()
        .filter(|keyset| keyset.unit == wallet.unit)
        .filter(|keyset| filter == KeysetFilter::All || keyset.active)
        .map(|keyset| (**keyset).clone())
        .collect();
    if keysets.is_empty() {
        return Err(Error::UnknownKeySet);
    }
    Ok(keysets)
}

impl WalletKeysets for Wallet {
    async fn refresh_keysets(&self) -> Result<Vec<KeySetInfo>, Error> {
        let metadata = self
            .metadata_cache
            .load_from_mint(&self.localstore, &self.mint_connector())
            .await?;
        select(self, &metadata, KeysetFilter::Active)
    }

    async fn get_mint_keysets(&self, filter: KeysetFilter) -> Result<Vec<KeySetInfo>, Error> {
        select(self, &*cached(self).await?, filter)
    }

    async fn lowest_fee_active_keyset(&self) -> Result<KeySetInfo, Error> {
        self.get_mint_keysets(KeysetFilter::Active)
            .await?
            .into_iter()
            .min_by_key(|keyset| keyset.input_fee_ppk)
            .ok_or(Error::NoActiveKeyset)
    }

    async fn load_keyset_keys(&self, keyset_id: Id) -> Result<Keys, Error> {
        cached(self)
            .await?
            .keys
            .get(&keyset_id)
            .map(|keys| (**keys).clone())
            .ok_or(Error::UnknownKeySet)
    }
}
