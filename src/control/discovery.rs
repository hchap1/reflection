//! Finding and connecting to the display application.
//!
//! The display is found by a UDP broadcast, which wifi delivers unreliably:
//! broadcast frames are never acknowledged or resent, and mesh networks often
//! drop them between nodes. So the address that worked last time is asked
//! directly first, which is delivered like ordinary traffic, and the broadcast
//! (repeated for several seconds) is only the fallback. Whichever succeeds is
//! remembered for next time.

use std::net::IpAddr;
use std::path::PathBuf;
use std::time::Duration;

use directories::ProjectDirs;
use lan_tcp::networking::node::Node;

use crate::backend::directories::storage::{APPLICATION, ORGANISATION, QUALIFIER};
use crate::error::Error;
use crate::{IDENTIFIER, PORT};

/// How long to wait for the last known address to answer
const PROBE_TIMEOUT: Duration = Duration::from_millis(1500);

/// How long to keep broadcasting for a display before giving up
const DISCOVERY_TIMEOUT: Duration = Duration::from_secs(5);

/// Connect to the display, trying its last known address before searching
pub async fn connect_to_display() -> Result<Node, Error> {
    if let Some(known) = last_display_address().await
        && let Ok(addr) = udp_discovery::client::probe(IDENTIFIER, known, PORT, PROBE_TIMEOUT).await
        && let Ok(node) = Node::spawn_client_from_information(IDENTIFIER, PORT, addr).await
    {
        remember_display_address(addr).await;
        return Ok(node);
    }

    let addr = udp_discovery::client::discover_timeout(IDENTIFIER, PORT, DISCOVERY_TIMEOUT)
        .await
        .map_err(|_| Error::DisplayNotFound)?;

    let node = Node::spawn_client_from_information(IDENTIFIER, PORT, addr).await?;
    remember_display_address(addr).await;
    Ok(node)
}

fn address_file() -> Option<PathBuf> {
    ProjectDirs::from(QUALIFIER, ORGANISATION, APPLICATION)
        .map(|dirs| dirs.data_local_dir().join("last_display_address"))
}

async fn last_display_address() -> Option<IpAddr> {
    let text = tokio::fs::read_to_string(address_file()?).await.ok()?;
    text.trim().parse().ok()
}

/// Best effort: failing to save only means the next start searches again
async fn remember_display_address(addr: IpAddr) {
    let Some(path) = address_file() else { return };
    if let Some(parent) = path.parent() {
        let _ = tokio::fs::create_dir_all(parent).await;
    }
    let _ = tokio::fs::write(path, addr.to_string()).await;
}
