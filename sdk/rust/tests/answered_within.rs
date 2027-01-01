#![allow(clippy::unwrap_used, clippy::expect_used)]

//! A call whose answer is due at once is answered within the bound, or fails as its connection lost; a call that
//! waits by design has no bound of its own. The bound is 60 s; here it is 400 ms, for every test of this file, so that
//! a call lost unheard fails within a test. A silent method is a stream lost while its connection lives: the
//! connection is answered, pinged and open throughout.

mod fake;

use std::time::{Duration, Instant};

use fake::Fake;
use tokio_stream::StreamExt;
use virtax::{Bytes, Error, Exec, Read, Transport};
use virtax_client::api::fs as api;

const BOUND: Duration = Duration::from_millis(400);

async fn start() -> (Fake, virtax::Client) {
    virtax_client::answer_within_up_to(Some(BOUND));
    Fake::start().await
}

/// What a call lost unheard comes to, which must be within the bound and never later.
async fn ended<T>(call: impl IntoFuture<Output = T>) -> T {
    tokio::time::timeout(BOUND + Duration::from_secs(5), call)
        .await
        .expect("the call ends within its bound")
}

#[track_caller]
fn lost(error: &Error) {
    assert!(
        matches!(error, Error::Transport(Transport::Broken { .. })),
        "{error:?}"
    );
    assert!(
        error
            .to_string()
            .contains("a control node did not answer within 0.4 s, and the call was given up"),
        "{error}"
    );
}

#[tokio::test]
async fn a_call_whose_answer_is_due_at_once_and_never_comes_fails_as_its_connection_lost() {
    let (fake, client) = start().await;
    fake.silence("Network.List");
    let started = Instant::now();
    let error = ended(client.networks().list()).await.unwrap_err();
    lost(&error);
    assert!(started.elapsed() < BOUND + Duration::from_secs(2));
}

#[tokio::test]
async fn a_call_due_at_once_that_answers_within_the_bound_is_answered() {
    let (fake, client) = start().await;
    fake.late("Network.List", BOUND / 4);
    assert_eq!(client.networks().list().await.unwrap().len(), 1);
}

#[tokio::test]
async fn a_call_that_waits_by_design_has_no_bound_of_its_own() {
    let (fake, client) = start().await;
    fake.late("Disk.Ready", BOUND * 3);
    client
        .disks()
        .create(Bytes::gib(1))
        .wait()
        .await
        .expect("a disk's wait is answered however long it takes");
}

#[tokio::test]
async fn an_upload_whose_answer_never_comes_fails_as_its_connection_lost() {
    let (fake, client) = start().await;
    fake.silence("Fs.Write");
    let error = ended(client.machine("mch_1").fs().write(
        "/f",
        tokio_stream::iter([b"x".to_vec()]),
        None,
        None,
    ))
    .await
    .unwrap_err();
    lost(&error);
}

#[tokio::test]
async fn an_uploads_bound_runs_from_its_last_piece_so_a_slow_upload_is_answered() {
    let (_fake, client) = start().await;
    let slowly = tokio_stream::iter(0..6u8)
        .throttle(BOUND / 2)
        .map(|n| vec![n]);
    client
        .machine("mch_1")
        .fs()
        .write("/f", slowly, None, None)
        .await
        .expect("each piece is sent within the bound of the one before");
}

#[tokio::test]
async fn an_upload_does_not_count_the_time_its_caller_takes_to_hand_on_a_piece() {
    let (_fake, client) = start().await;
    let slowly = tokio_stream::iter([vec![0u8], vec![1u8]]).then(|piece| async move {
        tokio::time::sleep(BOUND * 2).await;
        piece
    });
    ended(client.machine("mch_1").fs().write("/f", slowly, None, None))
        .await
        .expect("the caller's own time before and between its pieces is not counted");
}

#[tokio::test]
async fn a_guest_services_own_operation_has_no_bound_so_one_that_answers_after_it_is_answered() {
    let (fake, client) = start().await;
    fake.late("Inside.Call", BOUND * 3);
    fake.stream(
        "Inside.Call",
        &[virtax_client::api::inside::Chunk {
            bytes: b"done".to_vec(),
            ..Default::default()
        }],
    );
    let answered: Vec<Vec<u8>> = ended(async {
        client
            .machine("mch_1")
            .call(
                "backup",
                "/backup.Backup/Run",
                tokio_stream::iter([vec![1u8]]),
            )
            .await
            .expect("the call is answered, however long its service takes")
            .collect::<Result<_, _>>()
            .await
    })
    .await
    .expect("its answer whole");
    assert_eq!(answered, [b"done".to_vec()]);
}

fn pieces(silent_after: bool) -> Vec<api::Read> {
    let bytes = |text: &[u8]| api::Read {
        read: Some(api::read::Read::Bytes(text.to_vec())),
    };
    let mut pieces = vec![bytes(b"he"), bytes(b"llo")];
    if !silent_after {
        pieces.push(api::Read {
            read: Some(api::read::Read::End(api::End { sent: 5 })),
        });
    }
    pieces
}

#[tokio::test]
async fn a_read_that_goes_silent_after_its_pieces_fails_as_its_connection_lost() {
    let (fake, client) = start().await;
    fake.stream("Fs.Read", &pieces(true));
    fake.silence("Fs.Read");
    let read = client
        .machine("mch_1")
        .fs()
        .read("/f", None, None)
        .await
        .unwrap()
        .collect();
    let read: Vec<Result<Read, Error>> = ended(read).await;
    assert!(matches!(
        read[..2],
        [Ok(Read::Chunk(_)), Ok(Read::Chunk(_))]
    ));
    lost(read[2].as_ref().unwrap_err());
    assert_eq!(read.len(), 3, "{read:?}");
}

#[tokio::test]
async fn a_reads_bound_runs_from_when_the_caller_asks_so_a_caller_slower_than_the_bound_reads_it_whole()
 {
    let (fake, client) = start().await;
    fake.stream("Fs.Read", &pieces(false));
    let mut read = client
        .machine("mch_1")
        .fs()
        .read("/f", None, None)
        .await
        .unwrap();
    let mut had = Vec::new();
    while let Some(piece) = read.next().await {
        had.push(piece.unwrap());
        tokio::time::sleep(BOUND * 2).await;
    }
    assert!(matches!(
        had[..],
        [Read::Chunk(_), Read::Chunk(_), Read::End { .. }]
    ));
}

#[tokio::test]
async fn a_read_of_a_machines_logs_is_bounded_and_a_follow_of_them_is_not() {
    let (fake, client) = start().await;
    fake.silence("Inside.Logs");
    let machine = client.machine("mch_1");
    let mut read = machine.logs(false, None).await.unwrap();
    lost(&ended(read.next()).await.unwrap().unwrap_err());
    let mut followed = machine.logs(true, None).await.unwrap();
    assert!(
        tokio::time::timeout(BOUND * 3, followed.next())
            .await
            .is_err(),
        "a follow waits by design"
    );
}

#[tokio::test]
async fn a_command_whose_call_never_answers_its_headers_fails_as_its_connection_lost() {
    let (fake, client) = start().await;
    fake.silence("Inside.Exec");
    let error = ended(
        client
            .machine("mch_1")
            .exec(Exec::new(["true"]), tokio_stream::pending()),
    )
    .await
    .err()
    .expect("no headers within the bound");
    lost(&error);
}

#[tokio::test]
async fn a_command_that_has_started_has_no_bound_of_its_own_however_long_it_says_nothing() {
    let (fake, client) = start().await;
    fake.hold_open("Inside.Exec");
    let mut written = client
        .machine("mch_1")
        .exec(Exec::new(["sleep", "60"]), tokio_stream::pending())
        .await
        .unwrap();
    assert!(
        tokio::time::timeout(BOUND * 3, written.next())
            .await
            .is_err(),
        "a command waits by design"
    );
}
