#![allow(clippy::unwrap_used, clippy::expect_used)]

//! After a call given up unanswered, the client's next call goes to another node where it knows one, as after a
//! connection that broke. The bound is 60 s; here it is 400 ms, for every test of this file.

use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use tokio::net::TcpListener;
use tokio_stream::wrappers::TcpListenerStream;
use tonic::codegen::BoxStream;
use tonic::transport::Server;
use tonic::{Code, Request, Response, Status};
use virtax_client::Control;
use virtax_client::api::cluster::cluster_server::{Cluster, ClusterServer};
use virtax_client::api::cluster::{LeadershipAnswer, LeadershipRequest, NodesAnswer, NodesRequest};
use virtax_client::{Services, reach_addresses};

const BOUND: Duration = Duration::from_millis(400);

/// A node that answers, until it is made deaf: then it takes each call and says nothing, while its connection lives.
struct Fake {
    me: Control,
    deaf: Arc<AtomicBool>,
}

#[tonic::async_trait]
impl Cluster for Fake {
    async fn nodes(&self, _: Request<NodesRequest>) -> Result<Response<NodesAnswer>, Status> {
        if self.deaf.load(Ordering::SeqCst) {
            std::future::pending::<()>().await;
        }
        Ok(Response::new(NodesAnswer {
            controls: vec![self.me.clone()],
            members: Vec::new(),
            leader: None,
        }))
    }

    async fn leadership(
        &self,
        _: Request<LeadershipRequest>,
    ) -> Result<Response<BoxStream<LeadershipAnswer>>, Status> {
        Ok(Response::new(Box::pin(tokio_stream::pending())))
    }
}

async fn node(name: &str, at: &str) -> (SocketAddr, Arc<AtomicBool>) {
    let at = SocketAddr::new(at.parse().expect("an IP address"), virtax_client::api::PORT);
    let listener = TcpListener::bind(at)
        .await
        .expect("a loopback address to listen on");
    let deaf = Arc::new(AtomicBool::new(false));
    let me = Control {
        name: name.to_owned(),
        at: at.ip().to_string(),
        ..Default::default()
    };
    tokio::spawn(
        Server::builder()
            .add_service(ClusterServer::new(Fake {
                me,
                deaf: Arc::clone(&deaf),
            }))
            .serve_with_incoming(TcpListenerStream::new(listener)),
    );
    (at, deaf)
}

async fn answered(services: &mut Services) -> Result<String, Status> {
    let answer = tokio::time::timeout(
        BOUND + Duration::from_secs(5),
        services.cluster.nodes(NodesRequest {}),
    )
    .await
    .expect("a call ends within its bound")?
    .into_inner();
    Ok(answer
        .controls
        .into_iter()
        .next()
        .map(|control| control.name)
        .unwrap_or_default())
}

#[tokio::test]
async fn after_a_call_given_up_unanswered_the_next_goes_to_another_node() {
    virtax_client::answer_within_up_to(Some(BOUND));
    let (one, deaf) = node("one", "127.78.9.1").await;
    let (two, _) = node("two", "127.78.9.2").await;
    let mut services = reach_addresses(vec![one, two], None);
    tokio::time::timeout(Duration::from_secs(10), async {
        while answered(&mut services).await.ok().as_deref() != Some("one") {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("one answers, the first node known");

    deaf.store(true, Ordering::SeqCst);
    let given_up = answered(&mut services).await.expect_err("one says nothing");
    assert_eq!(given_up.code(), Code::Unavailable);
    assert!(
        given_up
            .message()
            .contains("a control node did not answer within 0.4 s, and the call was given up"),
        "{given_up}"
    );
    assert_eq!(answered(&mut services).await.expect("an answer"), "two");
    assert_eq!(answered(&mut services).await.expect("an answer"), "two");
}
