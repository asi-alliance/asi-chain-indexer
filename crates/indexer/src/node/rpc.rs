use super::schema::Profile;
use anyhow::{Context, Result, ensure};
use prost::Message;
use prost_reflect::{DynamicMessage, MessageDescriptor, MethodDescriptor, ReflectMessage, Value};
use std::time::Duration;
use tonic::{
    Request, Status, Streaming,
    client::Grpc,
    codec::{Codec, DecodeBuf, Decoder, EncodeBuf, Encoder},
    codegen::http::uri::PathAndQuery,
    transport::Channel,
};

struct NodeCodec(MessageDescriptor);
struct NodeEncoder;
struct NodeDecoder(MessageDescriptor);

impl Codec for NodeCodec {
    type Encode = DynamicMessage;
    type Decode = DynamicMessage;
    type Encoder = NodeEncoder;
    type Decoder = NodeDecoder;
    fn encoder(&mut self) -> Self::Encoder {
        NodeEncoder
    }
    fn decoder(&mut self) -> Self::Decoder {
        NodeDecoder(self.0.clone())
    }
}
impl Encoder for NodeEncoder {
    type Item = DynamicMessage;
    type Error = Status;
    fn encode(&mut self, item: Self::Item, dst: &mut EncodeBuf<'_>) -> Result<(), Status> {
        item.encode(dst)
            .map_err(|e| Status::internal(e.to_string()))
    }
}
impl Decoder for NodeDecoder {
    type Item = DynamicMessage;
    type Error = Status;
    fn decode(&mut self, src: &mut DecodeBuf<'_>) -> Result<Option<Self::Item>, Status> {
        DynamicMessage::decode(self.0.clone(), src)
            .map(Some)
            .map_err(|e| Status::data_loss(e.to_string()))
    }
}

#[derive(Clone)]
pub(super) struct Rpc {
    pub profile: Profile,
    pub channel: Channel,
    pub timeout: Duration,
    pub max_bytes: usize,
}

impl Rpc {
    fn request(
        &self,
        name: &str,
        fields: &[(&str, Value)],
        timeout: Duration,
    ) -> Result<(MethodDescriptor, Request<DynamicMessage>, PathAndQuery)> {
        let service = self
            .profile
            .pool()
            .get_service_by_name("casper.v1.DeployService")
            .context("node service descriptor missing")?;
        let method = service
            .methods()
            .find(|m| m.name() == name)
            .context("unknown RPC method")?;
        let mut query = DynamicMessage::new(method.input());
        for (field, value) in fields {
            query
                .try_set_field_by_name(field, value.clone())
                .with_context(|| format!("{name}.{field}"))?;
        }
        if self.profile == Profile::Classic && matches!(name, "getBlock" | "lastFinalizedBlock") {
            query.try_set_field_by_name("exactTransferAmounts", Value::Bool(true))?;
        }
        // The earlier cost-accounted API predates explicit missing-body replies.
        if name == "getBlocksByHeights" && self.profile != Profile::CostAccountedRho {
            query.try_set_field_by_name("include_missing", Value::Bool(true))?;
        }
        let path = format!("/{}/{name}", service.full_name()).parse()?;
        let mut request = Request::new(query);
        request.set_timeout(timeout);
        Ok((method, request, path))
    }

    async fn client(&self) -> Result<Grpc<Channel>> {
        let mut client = Grpc::new(self.channel.clone()).max_decoding_message_size(self.max_bytes);
        client.ready().await?;
        Ok(client)
    }

    pub async fn unary(
        &self,
        name: &str,
        fields: &[(&str, Value)],
        timeout: Duration,
    ) -> Result<DynamicMessage> {
        Ok(self
            .unary_response(name, fields, timeout)
            .await?
            .into_inner())
    }

    pub async fn unary_response(
        &self,
        name: &str,
        fields: &[(&str, Value)],
        timeout: Duration,
    ) -> Result<tonic::Response<DynamicMessage>> {
        let (method, query, path) = self.request(name, fields, timeout)?;
        tokio::time::timeout(timeout, async {
            Ok(self
                .client()
                .await?
                .unary(query, path, NodeCodec(method.output()))
                .await?)
        })
        .await
        .context("node unary deadline exceeded")?
    }

    pub async fn stream(
        &self,
        name: &str,
        fields: &[(&str, Value)],
    ) -> Result<Streaming<DynamicMessage>> {
        let (method, query, path) = self.request(name, fields, self.timeout)?;
        Ok(self
            .client()
            .await?
            .server_streaming(query, path, NodeCodec(method.output()))
            .await?
            .into_inner())
    }
}

pub(super) fn take_value(message: &mut DynamicMessage, name: &str) -> Result<Value> {
    message.take_field_by_name(name).with_context(|| {
        format!(
            "node returned {} without {name}",
            message.descriptor().name()
        )
    })
}

pub(super) fn payload(mut response: DynamicMessage, name: &str) -> Result<DynamicMessage> {
    if let Some(error) = response.take_field_by_name("error") {
        anyhow::bail!("observer service error: {error:?}");
    }
    let value = take_value(&mut response, name)?;
    let Value::Message(inner) = value else {
        anyhow::bail!("expected message field {name}")
    };
    Ok(inner)
}

pub(super) fn missing(message: DynamicMessage) -> Result<super::MissingBlock> {
    let hash = message
        .get_field_by_name("hash")
        .context("missing hash field")?;
    let hash = hash
        .as_bytes()
        .filter(|h| !h.is_empty())
        .context("observer returned an empty missing-body hash")?;
    let int = |f| {
        message
            .get_field_by_name(f)
            .and_then(|v| v.as_i64())
            .context("invalid missing-body height/floor")
    };
    let block_height = int("block_height")?;
    ensure!(block_height >= 0, "negative missing-body height");
    Ok(super::MissingBlock {
        block_hash: hex::encode(hash),
        block_height,
        prune_floor: int("prune_floor")?,
    })
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use axum::{Router, routing::post};
    use futures::{StreamExt, future, stream};
    use tokio::net::TcpListener;
    use tonic::{
        Response,
        server::{ServerStreamingService, UnaryService},
        transport::Server,
    };

    async fn serve(
        app: Router,
    ) -> (
        u16,
        tokio::task::JoinHandle<Result<(), tonic::transport::Error>>,
    ) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let incoming = stream::unfold(listener, |s| async move {
            let result = s.accept().await.map(|(io, _)| io);
            Some((result, s))
        });
        (
            port,
            tokio::spawn(
                Server::builder()
                    .add_routes(app.into())
                    .serve_with_incoming(incoming),
            ),
        )
    }

    struct GetBlock(Profile);

    impl UnaryService<DynamicMessage> for GetBlock {
        type Response = DynamicMessage;
        type Future = future::Ready<Result<Response<Self::Response>, Status>>;

        fn call(&mut self, req: Request<DynamicMessage>) -> Self::Future {
            let query = req.into_inner();
            let requested = query.get_field_by_name("hash");
            let hash = requested.as_deref().map_or("h1", |v| v.as_str().unwrap());
            let flag = query
                .get_field_by_name("exactTransferAmounts")
                .and_then(|v| v.as_bool());
            assert_eq!(flag, (self.0 == Profile::Classic).then_some(true));
            let new = |name| DynamicMessage::new(self.0.pool().get_message_by_name(name).unwrap());
            let mut light = new("casper.LightBlockInfo");
            light.set_field_by_name("blockHash", Value::String(hash.into()));
            light.set_field_by_name("blockNumber", Value::I64(1));
            light.set_field_by_name("deployCount", Value::I32(1));
            let mut deploy = new("casper.DeployInfo");
            deploy.set_field_by_name("sig", Value::String("d1".into()));
            deploy.set_field_by_name("deployer", Value::String("sender".into()));
            let price = if !self.0.uses_uint256() {
                Value::I64(123)
            } else {
                Value::String("123".into())
            };
            deploy.set_field_by_name("phloPrice", price);
            if hash == "large" {
                deploy.set_field_by_name("term", Value::String("x".repeat(5 * 1024 * 1024)));
            }
            let mut block = new("casper.BlockInfo");
            block.set_field_by_name("blockInfo", Value::Message(light));
            block.set_field_by_name("deploys", Value::List(vec![Value::Message(deploy)]));
            let mut response = new(if requested.is_some() {
                "casper.v1.BlockResponse"
            } else {
                "casper.v1.LastFinalizedBlockResponse"
            });
            response.set_field_by_name("blockInfo", Value::Message(block));
            future::ready(Ok(Response::new(response)))
        }
    }

    #[tokio::test]
    async fn grpc_loopback_sends_profile_specific_request_and_reads_exact_deploy_price() {
        for profile in [
            Profile::Classic,
            Profile::Uint256,
            Profile::CostAccountedRho,
            Profile::CaCanary,
        ] {
            let app = Router::new().route(
                "/casper.v1.DeployService/getBlock",
                post(move |req| async move {
                    let codec = NodeCodec(
                        profile
                            .pool()
                            .get_message_by_name("casper.BlockQuery")
                            .unwrap(),
                    );
                    tonic::server::Grpc::new(codec)
                        .unary(GetBlock(profile), req)
                        .await
                }),
            );
            let (port, server) = serve(app).await;
            let metrics = std::sync::Arc::new(crate::metrics::Metrics::default());
            let client = crate::node::NodeClient::new(
                "127.0.0.1",
                port,
                port,
                profile,
                Duration::from_secs(2),
                1024 * 1024,
            )
            .unwrap()
            .with_metrics(metrics.clone());
            let block = client.block_details("test").await.unwrap();
            assert_eq!(block["blockInfo"]["blockHash"], "test");
            assert_eq!(block["deploys"][0]["phloPrice"], 123);
            assert!(
                metrics.encode().unwrap().lines().any(|line| line
                    == "indexer_node_request_duration_seconds_count{request=\"block\"} 1")
            );
            let too_large = client.block_details("large").await.unwrap_err();
            assert!(
                too_large
                    .chain()
                    .filter_map(|e| e.downcast_ref::<Status>())
                    .any(|s| s.code() == tonic::Code::OutOfRange
                        || s.code() == tonic::Code::ResourceExhausted)
            );
            let larger = crate::node::NodeClient::new(
                "127.0.0.1",
                port,
                port,
                profile,
                Duration::from_secs(5),
                6 * 1024 * 1024,
            )
            .unwrap();
            assert_eq!(
                larger.block_details("large").await.unwrap()["deploys"][0]["term"]
                    .as_str()
                    .unwrap()
                    .len(),
                5 * 1024 * 1024
            );
            server.abort();
        }
    }

    struct Pending(Profile, Option<usize>);

    impl UnaryService<DynamicMessage> for Pending {
        type Response = DynamicMessage;
        type Future = future::Ready<Result<Response<Self::Response>, Status>>;

        fn call(&mut self, _: Request<DynamicMessage>) -> Self::Future {
            let new = |name| DynamicMessage::new(self.0.pool().get_message_by_name(name).unwrap());
            let mut deploy = new("casper.DeployDataProto");
            deploy.set_field_by_name("sig", Value::Bytes(vec![0xab].into()));
            deploy.set_field_by_name("validAfterBlockNumber", Value::I64(120));
            if self.0.uses_uint256() {
                deploy.set_field_by_name("phloPrice", Value::Bytes(vec![0; 32].into()));
            }
            if self.0 == Profile::CostAccountedRho {
                deploy.set_field_by_name("sig", Value::Bytes(vec![0xcd].into()));
                deploy.set_field_by_name("deployId", Value::Bytes(vec![0xab].into()));
            }
            let mut info = new("casper.PendingDeployInfo");
            info.set_field_by_name("deploy", Value::Message(deploy));
            let mut payload = new("casper.PendingDeploysResponsePayload");
            payload.set_field_by_name("deploys", Value::List(vec![Value::Message(info)]));
            payload.set_field_by_name("totalAvailable", Value::U32(1));
            let mut message = new("casper.v1.PendingDeploysResponse");
            message.set_field_by_name("payload", Value::Message(payload));
            let mut response = Response::new(message);
            if let Some(size) = self.1 {
                let entry = serde_json::json!({"sig":"ab", "observation":{
                    "proposal_height":120, "observed_at_ms":chrono::Utc::now().timestamp_millis()
                }});
                // Pad inside the array so both test sizes carry valid JSON.
                let evidence = format!("[{:>width$}]", entry.to_string(), width = size - 2);
                assert_eq!(evidence.len(), size);
                response
                    .metadata_mut()
                    .insert("x-asi-pending-observations-v1", evidence.parse().unwrap());
            }
            future::ready(Ok(response))
        }
    }

    #[tokio::test]
    async fn pending_rpc_keeps_the_signed_bound_separate_from_optional_evidence() {
        for profile in [
            Profile::Classic,
            Profile::Uint256,
            Profile::CaCanary,
            Profile::CostAccountedRho,
        ] {
            for (size, reason) in [
                (None, "unknown"),
                (Some(8192), "height"),
                (Some(8193), "unknown"),
            ] {
                let app = Router::new().route(
                    "/casper.v1.DeployService/getPendingDeploys",
                    post(move |req| async move {
                        let codec = NodeCodec(
                            profile
                                .pool()
                                .get_message_by_name("casper.PendingDeploysQuery")
                                .unwrap(),
                        );
                        tonic::server::Grpc::new(codec)
                            .unary(Pending(profile, size), req)
                            .await
                    }),
                );
                let (port, server) = serve(app).await;
                let client = crate::node::NodeClient::new(
                    "127.0.0.1",
                    port,
                    port,
                    profile,
                    Duration::from_secs(2),
                    1024 * 1024,
                )
                .unwrap();
                let result = client.pending_deploys(None, true).await;
                let poll = crate::pending::merge(&mut [None], vec![result], true);
                assert_eq!(poll.reachable, 1, "{profile} metadata size {size:?}");
                assert_eq!(poll.total_available, 1);
                assert_eq!(poll.rows[0]["sig"], "ab");
                assert_eq!(poll.rows[0]["isRejected"], false);
                let bound = poll.rows[0]["validAfterBlockNumber"].as_i64();
                let value =
                    poll.view
                        .describe("ab", bound, false, chrono::Utc::now().timestamp_millis());
                assert_eq!(value["earliest_possible_height"], 121);
                assert_eq!(value["coverage_complete"], true);
                assert_eq!(value["defer_reason"], reason);
                server.abort();
            }
        }
    }

    struct Range(Profile);
    impl ServerStreamingService<DynamicMessage> for Range {
        type Response = DynamicMessage;
        type ResponseStream = stream::BoxStream<'static, Result<DynamicMessage, Status>>;
        type Future = future::Ready<Result<Response<Self::ResponseStream>, Status>>;

        fn call(&mut self, req: Request<DynamicMessage>) -> Self::Future {
            let q = req.into_inner();
            assert_eq!(
                q.get_field_by_name("include_missing")
                    .and_then(|v| v.as_bool()),
                (self.0 != Profile::CostAccountedRho).then_some(true)
            );
            let profile = self.0;
            let end = q
                .get_field_by_name("endBlockNumber")
                .unwrap()
                .as_i64()
                .unwrap();
            let replies = stream::iter(1..=end)
                .then(move |height| async move {
                    if end > 3 {
                        tokio::time::sleep(Duration::from_millis(20)).await;
                    }
                    let new = |name| {
                        DynamicMessage::new(profile.pool().get_message_by_name(name).unwrap())
                    };
                    let mut reply = new("casper.v1.BlockInfoResponse");
                    if end != 3 || height != 2 {
                        let mut block = new("casper.LightBlockInfo");
                        block.set_field_by_name("blockNumber", Value::I64(height));
                        block.set_field_by_name("blockHash", Value::String(format!("h{height}")));
                        reply.set_field_by_name("blockInfo", Value::Message(block));
                    }
                    Ok(reply)
                })
                .boxed();
            future::ready(Ok(Response::new(replies)))
        }
    }

    fn range_router(profile: Profile) -> Router {
        Router::new().route(
            "/casper.v1.DeployService/getBlocksByHeights",
            post(move |req| async move {
                let codec = NodeCodec(
                    profile
                        .pool()
                        .get_message_by_name("casper.BlocksQueryByHeight")
                        .unwrap(),
                );
                tonic::server::Grpc::new(codec)
                    .server_streaming(Range(profile), req)
                    .await
            }),
        )
    }

    /// One finalized block at height 1 containing deployment d1.
    pub(crate) async fn sync_mock(
        profile: Profile,
    ) -> (
        u16,
        tokio::task::JoinHandle<Result<(), tonic::transport::Error>>,
    ) {
        let mut app = range_router(profile);
        for (method, query) in [
            ("getBlock", "casper.BlockQuery"),
            ("lastFinalizedBlock", "casper.LastFinalizedBlockQuery"),
        ] {
            app = app.route(
                &format!("/casper.v1.DeployService/{method}"),
                post(move |req| async move {
                    let codec = NodeCodec(profile.pool().get_message_by_name(query).unwrap());
                    tonic::server::Grpc::new(codec)
                        .unary(GetBlock(profile), req)
                        .await
                }),
            );
        }
        serve(app).await
    }

    #[tokio::test]
    async fn partial_or_overdue_range_never_returns_a_truncated_page() {
        for profile in [
            Profile::Classic,
            Profile::Uint256,
            Profile::CostAccountedRho,
            Profile::CaCanary,
        ] {
            let (port, server) = serve(range_router(profile)).await;
            let client = crate::node::NodeClient::new(
                "127.0.0.1",
                port,
                port,
                profile,
                Duration::from_millis(300),
                1024 * 1024,
            )
            .unwrap();
            assert_eq!(client.blocks_by_height(1, 2).await.unwrap().blocks.len(), 2);
            assert!(client.blocks_by_height(1, 3).await.is_err());
            // Every item arrives within the configured timeout, but the complete
            // stream exceeds it. A per-item timeout alone would keep this page alive.
            let late =
                tokio::time::timeout(Duration::from_secs(2), client.blocks_by_height(1, 300)).await;
            assert!(
                late.expect("expected a deadline for the entire range")
                    .is_err()
            );
            server.abort();
        }
    }
}
