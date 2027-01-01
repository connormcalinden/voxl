//! Authenticated media sockets for one desktop connection. See web/src/uplink.ts.

use tokio::runtime::Handle;

/// Both devices on one desktop use the desktop worker's runtime and clock.
pub(crate) struct Media {
    rt: Option<Handle>,
    epoch: std::time::Instant,
}

impl Default for Media {
    fn default() -> Self {
        Self {
            rt: Handle::try_current().ok(),
            epoch: std::time::Instant::now(),
        }
    }
}
