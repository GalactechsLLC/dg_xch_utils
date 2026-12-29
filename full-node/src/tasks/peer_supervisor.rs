use crate::server::NodeServices;
use log::debug;
use portfu::prelude::{PortfuError, State, task};

/// Own outbound peer slots and introducer refresh under Portfu's task lifecycle.
#[task]
pub async fn peer_supervisor(server: State<portfu::prelude::Server>) -> Result<(), PortfuError> {
    let Some(services) = super::node_state::<NodeServices>(&server.0).await else {
        return Ok(());
    };
    debug!("peer supervisor task starting");
    services.0.run_peer_supervisor().await;
    debug!("peer supervisor task stopped");
    Ok(())
}
