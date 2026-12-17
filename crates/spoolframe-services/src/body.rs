//! What a resource a service opened is read from (RFC-016 §3.8):
//! services open, the handler frames. How the bytes are sent, in what
//! parts and within what stall, is the handler's.

use std::sync::Arc;

/// An opened resource's bytes.
pub enum Body {
    Bytes(Vec<u8>),
    /// A file, with what keeps it there and in its place while it is sent.
    File {
        file: tokio::fs::File,
        holds: Holds,
    },
    /// A paired server's answer, as it arrives (P8-04): a playback played
    /// from there through this server, or a download of its item's (P8-07)
    /// read there, with its hold on the pair's connection.
    Relayed {
        read: Box<dyn crate::playback::OriginStream>,
        hold: Option<crate::federation::DownloadHold>,
        /// Where a playback's relayed bytes are counted as they are sent on.
        counted: Option<Arc<crate::metrics::Counter>>,
    },
}

/// What a file's read holds until it is sent.
#[derive(Default)]
pub struct Holds {
    /// A download's (PX-38): the area removes no file being read.
    pub download: Option<crate::downloads::DownloadRead>,
    /// A paired server's user's read off the LAN (P8-07): its place among
    /// the download reads.
    pub slot: Option<crate::uplink::DownloadSlot>,
}
