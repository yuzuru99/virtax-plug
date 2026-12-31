//! One server stopped while its process lives leaves the reading on of let-go
//! inputs as it was (passed): only the process's own end stops it, so that a
//! hosted or inside server ending never brings back what that reading mends.

use std::convert::Infallible;
use std::future::Ready;
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use tonic::body::Body;
use tonic::codegen::http;

/// How long the caller holds its input open after the server's own stop.
const HELD: Duration = Duration::from_millis(300);
/// Below the five seconds an input is read on at most.
const ENDS_WITHIN: Duration = Duration::from_secs(4);

/// A service that answers every call at once, without reading its input.
#[derive(Clone)]
struct AnswersAtOnce;

impl tonic::server::NamedService for AnswersAtOnce {
    const NAME: &'static str = "virtax.test.AnswersAtOnce";
}

impl tower::Service<http::Request<Body>> for AnswersAtOnce {
    type Response = http::Response<Body>;
    type Error = Infallible;
    type Future = Ready<Result<http::Response<Body>, Infallible>>;

    fn poll_ready(&mut self, _: &mut Context<'_>) -> Poll<Result<(), Infallible>> {
        Poll::Ready(Ok(()))
    }

    fn call(&mut self, request: http::Request<Body>) -> Self::Future {
        drop(request);
        let answer = http::Response::builder()
            .header("content-type", "application/grpc")
            .header("grpc-status", "0")
            .body(Body::empty())
            .expect("an answer");
        std::future::ready(Ok(answer))
    }
}

#[tokio::test]
async fn a_server_stopped_while_its_process_lives_still_reads_a_let_go_input_to_its_end() {
    let at = std::net::TcpListener::bind("127.0.0.1:0")
        .and_then(|free| free.local_addr())
        .expect("a free port");
    let stop = tokio_util::sync::CancellationToken::new();
    let serving = tokio::spawn(virtax_program::serve_tcp(
        virtax_program::server().add_service(virtax_program::passed::CutIsFailure(AnswersAtOnce)),
        at,
        stop.clone(),
    ));
    let connection = loop {
        match tokio::net::TcpStream::connect(at).await {
            Ok(connection) => break connection,
            Err(_) => tokio::time::sleep(Duration::from_millis(10)).await,
        }
    };
    let (mut calls, driving) = h2::client::handshake(connection)
        .await
        .expect("an HTTP/2 connection");
    tokio::spawn(driving);
    let asked = http::Request::post(format!("http://{at}/virtax.test.AnswersAtOnce/Call"))
        .header("content-type", "application/grpc")
        .header("te", "trailers")
        .body(())
        .expect("a request");
    let (answer, mut held) = calls.send_request(asked, false).expect("the call is sent");
    let answer = answer.await.expect("the call is answered");
    assert_eq!(answer.status(), http::StatusCode::OK);

    let told = Instant::now();
    stop.cancel();
    tokio::time::sleep(HELD).await;
    held.send_data(
        tonic::codegen::Bytes::from_static(&[0, 0, 0, 0, 4, 1, 2, 3, 4]),
        true,
    )
    .expect("the late input is sent");
    tokio::time::timeout(ENDS_WITHIN, serving)
        .await
        .expect("the server ends once the input it reads on ends")
        .expect("the server's task")
        .expect("the server ends cleanly");
    let took = told.elapsed();
    println!("the server ended {took:?} after its own stop");
    assert!(
        took >= HELD,
        "the server's own stop ended its reading on: it ended {took:?} after it, before the input's end"
    );
    drop((answer, calls));
}
