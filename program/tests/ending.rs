//! A program told to end ends at once, whatever its callers still hold: the
//! input of a call already over is not waited for (passed).

use std::convert::Infallible;
use std::future::Ready;
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use tonic::body::Body;
use tonic::codegen::http;

/// How long a server told to end may take with a caller holding the input of
/// a call that is over: far below the five seconds that input is read on.
const ENDS_WITHIN: Duration = Duration::from_secs(1);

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
async fn a_tcp_server_told_to_end_ends_at_once_while_a_caller_holds_an_input() {
    let at = std::net::TcpListener::bind("127.0.0.1:0")
        .and_then(|free| free.local_addr())
        .expect("a free port");
    let stop = virtax_program::stop_on_signals().expect("the stop");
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
    let (answer, held) = calls.send_request(asked, false).expect("the call is sent");
    let answer = answer.await.expect("the call is answered");
    assert_eq!(answer.status(), http::StatusCode::OK);

    let told = Instant::now();
    stop.cancel();
    tokio::time::timeout(ENDS_WITHIN, serving)
        .await
        .expect("a server told to end ends at once, though its caller holds an input")
        .expect("the server's task")
        .expect("the server ends cleanly");
    println!("the server ended {:?} after its stop", told.elapsed());
    drop((held, answer, calls));
}
