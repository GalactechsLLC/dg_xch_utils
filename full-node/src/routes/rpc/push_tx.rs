use super::*;
use crate::tx_admission::{TxAdmissionError, admit_spend_bundle};

pub const PATH: &str = "/push_tx";
#[portfu::prelude::post("/push_tx", client_trust = "rpc-clients")]
pub async fn route(
    node: State<Node>,
    connection: ConnectionInfo,
    request: &mut Request,
) -> Result<Response, PortfuError> {
    check_access_policy!(
        connection,
        RpcAccessPolicy::PrivateCa | RpcAccessPolicy::Loopback
    );
    serve_portfu_with_body_limit(
        node,
        request,
        crate::rpc::MAX_PUSH_TX_BODY_BYTES,
        |node, body| async move {
            let node = node.as_ref();
            let body = body.as_slice();
            let out = {
                let req: PushTxRequest = parse(body)?;
                let admission = admit_spend_bundle(
                    node.store.as_ref(),
                    &node.mempool,
                    &node.constants,
                    &node.tx_announce,
                    req.spend_bundle,
                )
                .await;
                match admission {
                    Ok(_name) => obj_with("status", Value::from("SUCCESS")),
                    Err(TxAdmissionError::Store(e)) => return Err(RpcError::Store(e)),
                    Err(TxAdmissionError::Corrupt(e)) => return Err(RpcError::Corrupt(e)),
                    Err(e) => {
                        let (status, err_name) = e.ack();
                        if status == TXStatus::PENDING {
                            let mut out = obj_with("status", Value::from("PENDING"));
                            out.insert("error".to_owned(), Value::from(err_name));
                            out
                        } else {
                            return Err(RpcError::BadRequest(format!(
                                "Failed to include transaction, error {err_name}"
                            )));
                        }
                    }
                }
            };
            Ok(Some(out))
        },
    )
    .await
}
