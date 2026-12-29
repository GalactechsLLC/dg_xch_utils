use super::*;
use dg_xch_core::protocols::explorer::{CoinCountsRequest, CoinCountsResponse};
pub const PATH: &str = "/get_coin_counts";
#[portfu::prelude::post("/get_coin_counts", client_trust = "rpc-clients")]
pub async fn route(
    node: State<Node>,
    connection: ConnectionInfo,
    request: &mut Request,
) -> Result<Response, PortfuError> {
    check_access_policy!(
        connection,
        RpcAccessPolicy::PrivateCa | RpcAccessPolicy::Loopback
    );
    serve_portfu(node, request, |node, body| async move {
        let req: CoinCountsRequest = parse(&body)?;
        let peak = pinned_peak(&node, &req.peak_hash).await?;
        // The counts change in the same commit as the peak, so an unchanged peak on both
        // sides of the read means they belong to it.
        let (total, spent) = node.store.coin_counts().await?;
        still_pinned(&node, peak).await?;
        let unspent = total
            .checked_sub(spent)
            .ok_or_else(|| RpcError::Corrupt("Spent coins exceed all coins".into()))?;
        let response = CoinCountsResponse {
            success: true,
            peak_hash: peak.0,
            height: peak.1,
            total_count: total,
            spent_count: spent,
            unspent_count: unspent,
        };
        Ok(Some(
            serde_json::from_value(to_value(&response)?)
                .map_err(|error| RpcError::Corrupt(error.to_string()))?,
        ))
    })
    .await
}
