use super::*;
pub const PATH: &str = "/get_block_count_metrics";
#[portfu::prelude::post("/get_block_count_metrics", client_trust = "rpc-clients")]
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
        let _: Map<String, Value> = parse_or_default(&body)?;
        let metrics = node.store.block_count_metrics().await?;
        Ok(Some(envelope("metrics", &metrics)?))
    })
    .await
}
