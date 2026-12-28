use bdk_core::bitcoin::{BlockHash, ScriptBuf, Txid};

/// Error of a request to a waterfalls server.
#[derive(Debug)]
#[non_exhaustive]
pub enum Error {
    /// Error of the underlying client.
    Client(Box<waterfalls_client::Error>),
    /// The script has no address, and the server can be queried by address only.
    NonAddressScript(ScriptBuf),
    /// The chain changed while the data was being fetched, for a reorg or for new blocks arriving
    /// while reading a long history. Try again with a new request.
    ChainChanged,
    /// A transaction reported by the server can't be downloaded from it. It's transient if the
    /// transaction has just left the mempool.
    MissingTx(Txid),
    /// The chain of the server has no block in common with the local one, down to the given
    /// block: the server is likely on another network.
    NoPointOfAgreement(BlockHash),
    /// The server sent a response that makes no sense.
    InvalidResponse(String),
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Error::Client(e) => write!(f, "waterfalls client error: {e}"),
            Error::NonAddressScript(spk) => write!(f, "script '{spk}' has no address"),
            Error::ChainChanged => write!(f, "the chain changed while fetching data, try again"),
            Error::MissingTx(txid) => write!(f, "server can't provide transaction {txid}"),
            Error::NoPointOfAgreement(hash) => {
                write!(f, "server chain doesn't include local block {hash}")
            }
            Error::InvalidResponse(details) => write!(f, "invalid server response: {details}"),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Error::Client(e) => Some(e),
            _ => None,
        }
    }
}

impl From<waterfalls_client::Error> for Error {
    fn from(e: waterfalls_client::Error) -> Self {
        Error::Client(Box::new(e))
    }
}
