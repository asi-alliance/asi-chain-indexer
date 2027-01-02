use super::*;
use crate::node::NodeClient;

struct TokenStatus(Option<u32>);

impl UnaryService<DynamicMessage> for TokenStatus {
    type Response = DynamicMessage;
    type Future = future::Ready<Result<Response<Self::Response>, Status>>;

    fn call(&mut self, _: Request<DynamicMessage>) -> Self::Future {
        let mut status = wire_message("casper.Status");
        status.set_field_by_name("minPhloPrice", Value::String("1".into()));
        if let Some(decimals) = self.0 {
            status.set_field_by_name("nativeTokenSymbol", Value::String("TEST".into()));
            status.set_field_by_name("nativeTokenDecimals", Value::U32(decimals));
        }
        let mut response = wire_message("casper.v1.StatusResponse");
        response.set_field_by_name("status", Value::Message(status));
        future::ready(Ok(Response::new(response)))
    }
}

#[tokio::test]
async fn uint256_checks_native_precision_and_defaults_to_eight_without_metadata() -> Result<()> {
    for (reported, expected, mismatched) in [(Some(8), 8, 18), (Some(18), 18, 8), (None, 8, 18)] {
        let app = Router::new().route(
            "/casper.v1.DeployService/status",
            post(move |req| async move {
                let codec = NodeCodec(
                    schema::pool()
                        .get_message_by_name("google.protobuf.Empty")
                        .unwrap(),
                );
                tonic::server::Grpc::new(codec)
                    .unary(TokenStatus(reported), req)
                    .await
            }),
        );
        let (port, server) = serve(app).await;
        let node = NodeClient::new("127.0.0.1", port, port, Duration::from_secs(5), 1024)?;
        let error = node.require_native_precision(mismatched).await.unwrap_err();
        assert_eq!(
            error.to_string(),
            format!("node native token decimals {expected} differ from configured {mismatched}")
        );
        node.require_native_precision(expected).await?;
        server.abort();
    }
    Ok(())
}
