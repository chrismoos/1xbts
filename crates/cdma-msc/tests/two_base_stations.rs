//! End-to-end exercise of the MSC serving two base stations at once: both
//! enroll over their management planes, the MSC dials each one's A1 address,
//! colliding wire call ids stay distinct inside the MSC, sends route to the
//! owning node, and one node detaching leaves the other untouched.

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use cdma_ios::transport::{A1Listener, A1Role, A1TransportEvent, A1TransportSender, A1pConfig};
use cdma_ios::{EncodedA1Message, Message, MessageType};
use cdma_msc::call_control::CallId;
use cdma_msc::config::BaseStationConfig;
use cdma_msc::grpc::base_station::v1::base_station_service_server::{
    BaseStationService, BaseStationServiceServer,
};
use cdma_msc::grpc::base_station::v1::{EnrollRequest, EnrollResponse, ServedCell};
use cdma_msc::grpc::bsc::v1::CellId as ProtoCellId;
use cdma_msc::{A1Event, BaseStationId, BaseStations, MscA1Endpoint};
use tokio::net::TcpListener;
use tokio::sync::mpsc;
use tokio_stream::wrappers::TcpListenerStream;
use tonic::{Request, Response, Status};

const WAIT: Duration = Duration::from_secs(30);
const COLLIDING_WIRE_ID: u64 = 7;
const MSC_ALLOCATED_ID: u64 = 4242;
const TEST_RTO_INITIAL_MS: u32 = 200;
const TEST_RTO_MIN_MS: u32 = 200;
const TEST_RTO_MAX_MS: u32 = 1_000;

fn in_process_udp_port() -> u16 {
    static PORT: std::sync::OnceLock<u16> = std::sync::OnceLock::new();
    *PORT.get_or_init(|| {
        std::net::UdpSocket::bind("0.0.0.0:0")
            .and_then(|socket| socket.local_addr())
            .expect("a free UDP port")
            .port()
    })
}

fn in_process(mut config: A1pConfig) -> A1pConfig {
    config.sctp.fallback_udp_encapsulation.local_port = in_process_udp_port();
    config.sctp.fallback_udp_encapsulation.remote_port = in_process_udp_port();
    config.sctp.rto_initial_ms = Some(TEST_RTO_INITIAL_MS);
    config.sctp.rto_min_ms = Some(TEST_RTO_MIN_MS);
    config.sctp.rto_max_ms = Some(TEST_RTO_MAX_MS);
    config
}

fn msc_config() -> A1pConfig {
    in_process(A1pConfig::for_role(A1Role::Msc))
}

struct FakeEnrollService {
    supports_binary_sms_adds_page: bool,
    node_id: &'static str,
    a1_addr: SocketAddr,
    cell: u32,
    sid: u32,
}

#[tonic::async_trait]
impl BaseStationService for FakeEnrollService {
    async fn enroll(
        &self,
        _request: Request<EnrollRequest>,
    ) -> Result<Response<EnrollResponse>, Status> {
        Ok(Response::new(EnrollResponse {
            supports_binary_sms_adds_page: self.supports_binary_sms_adds_page,
            node_id: self.node_id.to_string(),
            a1_addr: self.a1_addr.to_string(),
            cells: vec![ServedCell {
                cell: Some(ProtoCellId {
                    cell: self.cell,
                    sector: 0,
                }),
                sid: self.sid,
                nid: 1,
                mcc_digits: "310".to_string(),
                imsi_11_12_digits: "00".to_string(),
                in_service: true,
                reg_prd: None,
            }],
        }))
    }
}

type A1Link = (A1TransportSender, mpsc::Receiver<A1TransportEvent>);

/// One fake base station: an enrollment gRPC server plus an A1 listener that
/// hands each accepted connection to the test.
struct FakeNode {
    endpoint: String,
    links: mpsc::UnboundedReceiver<A1Link>,
}

async fn start_fake_node(
    node_id: &'static str,
    cell: u32,
    sid: u32,
    supports_binary_sms_adds_page: bool,
) -> FakeNode {
    let a1_listener = A1Listener::bind(
        &["127.0.0.1:0".parse().unwrap()],
        in_process(A1pConfig::for_role(A1Role::BaseStation)),
        A1Role::BaseStation,
    )
    .expect("this test needs kernel SCTP");
    let a1_addr = a1_listener.local_addr().unwrap();
    let (links_tx, links) = mpsc::unbounded_channel();
    tokio::spawn(async move {
        loop {
            let Ok(link) = cdma_ios::transport::accept_with_retry(&a1_listener).await else {
                return;
            };
            if links_tx.send(link).is_err() {
                return;
            }
        }
    });

    let grpc_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}", grpc_listener.local_addr().unwrap());
    let service = FakeEnrollService {
        supports_binary_sms_adds_page,
        node_id,
        a1_addr,
        cell,
        sid,
    };
    tokio::spawn(
        tonic::transport::Server::builder()
            .add_service(BaseStationServiceServer::new(service))
            .serve_with_incoming(TcpListenerStream::new(grpc_listener)),
    );

    FakeNode { endpoint, links }
}

fn origination(call_id: u64) -> EncodedA1Message {
    let payload = cdma_ios::CompleteLayer3InformationMessage {
        cell_identifier: cdma_ios::CellId { cell: 1, sector: 0 },
        layer3_information: cdma_ios::Layer3Information(vec![0x05, 0x00, 0x08]),
    }
    .encode()
    .unwrap();
    EncodedA1Message::from_message_for_call(
        &Message::new(MessageType::CompleteLayer3Information, payload),
        Some(call_id),
    )
}

fn clear_command(call_id: u64) -> EncodedA1Message {
    let payload = cdma_ios::ClearCommandMessage {
        cause: cdma_ios::Cause(0x09),
        cause_layer3: None,
    }
    .encode()
    .unwrap();
    EncodedA1Message::from_message_for_call(
        &Message::new(MessageType::ClearCommand, payload),
        Some(call_id),
    )
}

fn page(call_id: u64) -> EncodedA1Message {
    let payload = cdma_ios::PagingRequestMessage {
        mobile_identity_imsi: cdma_ios::MobileIdentity::Imsi("310009176936269".into()),
        mobile_identity_meid: None,
        tag: Some(cdma_ios::Tag(call_id as u32)),
        cell_identifier_list: None,
        slot_cycle_index: None,
        service_option: None,
        is2000_mobile_capabilities: None,
    }
    .encode()
    .unwrap();
    EncodedA1Message::from_message_for_call(
        &Message::new(MessageType::PagingRequest, payload),
        Some(call_id),
    )
}

async fn next_event(nodes: &Arc<BaseStations>) -> A1Event {
    tokio::time::timeout(WAIT, nodes.recv())
        .await
        .expect("timed out waiting for an A1 event")
        .expect("event stream ended")
}

async fn wait_attached(nodes: &Arc<BaseStations>) -> BaseStationId {
    loop {
        if let A1Event::Attached(node) = next_event(nodes).await {
            return node;
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn two_base_stations_enroll_route_and_detach_independently() {
    let mut node_a = start_fake_node("bsc-a", 1, 100, true).await;
    let mut node_b = start_fake_node("bsc-b", 2, 200, false).await;

    let nodes = BaseStations::new(&[
        BaseStationConfig {
            management_endpoint: node_a.endpoint.clone(),
            id: None,
            a1p: msc_config(),
        },
        BaseStationConfig {
            management_endpoint: node_b.endpoint.clone(),
            id: None,
            a1p: msc_config(),
        },
    ]);
    nodes.spawn_attach_tasks();

    let first = wait_attached(&nodes).await;
    let second = wait_attached(&nodes).await;
    let mut attached = vec![first.0.clone(), second.0.clone()];
    attached.sort();
    assert_eq!(attached, ["bsc-a", "bsc-b"]);

    let (link_a, mut rx_a) = tokio::time::timeout(WAIT, node_a.links.recv())
        .await
        .unwrap()
        .expect("node a accepted the MSC");
    let (link_b, mut rx_b) = tokio::time::timeout(WAIT, node_b.links.recv())
        .await
        .unwrap()
        .expect("node b accepted the MSC");

    let id_a = BaseStationId("bsc-a".to_string());
    let id_b = BaseStationId("bsc-b".to_string());
    assert!(nodes.is_attached(&id_a));
    assert!(nodes.is_attached(&id_b));
    assert!(nodes.supports_binary_sms_adds_page(&id_a));
    assert!(!nodes.supports_binary_sms_adds_page(&id_b));

    let summaries = nodes.summaries();
    assert_eq!(summaries.len(), 2);
    for summary in &summaries {
        assert!(summary.attached, "{summary:?}");
        let cells: Vec<u16> = summary.cells.iter().map(|c| c.cell.cell).collect();
        match summary.node_id.as_ref().map(|n| n.0.as_str()) {
            Some("bsc-a") => assert_eq!(cells, [1]),
            Some("bsc-b") => assert_eq!(cells, [2]),
            other => panic!("unexpected node {other:?}"),
        }
    }
    let served = nodes
        .served_cell(&id_b, cdma_ios::CellId { cell: 2, sector: 0 })
        .expect("node b's cell is enrolled");
    assert_eq!(served.sid, 200);

    // Each association numbers its connections from the same base, so both
    // nodes' first calls arrive under the same wire id. The MSC must keep them
    // apart.
    link_a.send(&origination(COLLIDING_WIRE_ID)).await.unwrap();
    let (from_node, internal_a) = match next_event(&nodes).await {
        A1Event::Message { node, message } => (node, message.call_id().unwrap()),
        other => panic!("expected a message, got {other:?}"),
    };
    assert_eq!(from_node, id_a);
    link_b.send(&origination(COLLIDING_WIRE_ID)).await.unwrap();
    let (from_node, internal_b) = match next_event(&nodes).await {
        A1Event::Message { node, message } => (node, message.call_id().unwrap()),
        other => panic!("expected a message, got {other:?}"),
    };
    assert_eq!(from_node, id_b);
    assert_ne!(internal_a, internal_b);

    // A call-scoped send comes out on the owning node's connection.
    nodes.send(clear_command(internal_b)).await.unwrap();
    match tokio::time::timeout(WAIT, rx_b.recv()).await.unwrap() {
        Some(A1TransportEvent::Message(message)) => {
            assert_eq!(message.call_id(), Some(COLLIDING_WIRE_ID));
        }
        other => panic!("expected node b to receive the send, got {other:?}"),
    }

    // An MSC-allocated id bound to a node routes its page there.
    nodes.bind_call(CallId(MSC_ALLOCATED_ID), &id_a);
    nodes.send(page(MSC_ALLOCATED_ID)).await.unwrap();
    match tokio::time::timeout(WAIT, rx_a.recv()).await.unwrap() {
        Some(A1TransportEvent::Message(message)) => {
            assert_eq!(message.message_type(), MessageType::PagingRequest);
            assert_eq!(message.call_id(), None, "a page is connectionless");
        }
        other => panic!("expected node a to receive the send, got {other:?}"),
    }

    // Node a goes away. The MSC hands the runtime that node's calls, keeps
    // node b attached, and re-attaches node a when it comes back.
    drop(link_a);
    drop(rx_a);
    let (detached_node, mut dropped) = loop {
        match next_event(&nodes).await {
            A1Event::Detached { node, calls } => break (node, calls),
            A1Event::Message { .. } => continue,
            other => panic!("expected a detach, got {other:?}"),
        }
    };
    assert_eq!(detached_node, id_a);
    let mut dropped: Vec<u64> = dropped.drain(..).map(|call| call.0).collect();
    dropped.sort();
    let mut expected = vec![internal_a, MSC_ALLOCATED_ID];
    expected.sort();
    assert_eq!(dropped, expected);

    assert!(nodes.is_attached(&id_b));
    assert!(nodes.node_for_call(CallId(internal_b)).is_some());
    nodes.send(clear_command(internal_b)).await.unwrap();
    match tokio::time::timeout(WAIT, rx_b.recv()).await.unwrap() {
        Some(A1TransportEvent::Message(message)) => {
            assert_eq!(message.call_id(), Some(COLLIDING_WIRE_ID));
        }
        other => panic!("expected node b to keep receiving, got {other:?}"),
    }

    assert_eq!(wait_attached(&nodes).await, id_a);
    let _relink = tokio::time::timeout(WAIT, node_a.links.recv())
        .await
        .unwrap()
        .expect("node a accepted the MSC again");
    assert!(nodes.is_attached(&id_a));
}
