use super::*;
use dg_xch_core::protocols::explorer::{CoinListRequest, CoinListResponse};
pub const PATH: &str = "/get_coin_list";
#[portfu::prelude::post("/get_coin_list", client_trust = "rpc-clients")]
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
        let req: CoinListRequest = parse(&body)?;
        req.validate().map_err(|e| RpcError::BadRequest(e.into()))?;
        let _permit = EXPLORER_WORK
            .try_acquire()
            .map_err(|_| RpcError::BadRequest("Explorer queries busy; retry later".into()))?;
        let peak = pinned_peak(&node, &req.peak_hash).await?;
        let (total, coin_records) = tokio::time::timeout(Duration::from_secs(6), async {
            Ok::<_, RpcError>(node.store.coin_list(&req, peak.1).await?)
        })
        .await
        .map_err(|_| RpcError::BadRequest("Explorer query timed out".into()))??;
        still_pinned(&node, peak).await?;
        let response = CoinListResponse {
            success: true,
            peak_hash: peak.0,
            height: peak.1,
            total,
            coin_records,
        };
        Ok(Some(
            serde_json::from_value(to_value(&response)?)
                .map_err(|error| RpcError::Corrupt(error.to_string()))?,
        ))
    })
    .await
}
