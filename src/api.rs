//! The requests of `waterfalls-client`, with their responses checked.

use bdk_core::bitcoin::{Address, BlockHash};
use waterfalls_client::{api::BlockMeta, api::TxSeen, BlockingClient};

use crate::Error;

/// A page of the histories of some addresses.
pub(crate) struct AddressesPage {
    /// The history of each address, in the order of the request.
    pub histories: Vec<Vec<TxSeen>>,
    /// The addresses whose history continues in the next page.
    pub has_more: Vec<String>,
    /// The chain tip the histories refer to.
    pub tip: BlockMeta,
}

/// Get `page` of the histories of `addresses`. Pages after the first are for a single address.
pub(crate) fn addresses(
    client: &BlockingClient,
    addresses: &[Address],
    page: u16,
) -> Result<AddressesPage, Error> {
    let mut response = match addresses {
        [address] => client.waterfalls_address_page(address, page)?,
        _ => client.waterfalls_addresses(addresses)?,
    };
    let histories = response.txs_seen.remove("addresses").unwrap_or_default();
    if histories.len() != addresses.len() {
        return Err(Error::InvalidResponse(format!(
            "{} histories for {} addresses",
            histories.len(),
            addresses.len()
        )));
    }
    Ok(AddressesPage {
        histories,
        has_more: response.has_more.unwrap_or_default(),
        tip: response
            .tip_meta
            .ok_or_else(|| Error::InvalidResponse("missing tip".to_string()))?,
    })
}

/// The hash of the block at `height`, `None` if the chain of the server is shorter.
pub(crate) fn block_hash(client: &BlockingClient, height: u32) -> Result<Option<BlockHash>, Error> {
    match client.get_block_hash(height) {
        Ok(hash) => Ok(Some(hash)),
        Err(waterfalls_client::Error::HttpResponse { status: 404, .. }) => Ok(None),
        Err(e) => Err(e.into()),
    }
}
