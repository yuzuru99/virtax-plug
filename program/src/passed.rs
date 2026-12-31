//! A caller's request stream passed on to the next call: what it carries,
//! until it ends where its sender ended it. One that stops any other way (a
//! message too large, a caller gone, a caller that cancelled) has failed:
//! the next call fails too, so that its peer sees the stream fail and never
//! end, and the caller is answered with what the stream failed with.
//!
//! tonic reads a request stream reset with CANCEL as its end; so the next
//! call is failed by an item its encoder refuses (hyper then resets it with
//! INTERNAL_ERROR), and a server reads a caller's CANCEL as a failure
//! (CutIsFailure) before tonic does.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll, ready};

use http_body::Frame;
use tokio::sync::{mpsc, oneshot};
use tokio_stream::{Stream, StreamExt};
use tonic::Status;
use tonic::codec::{Codec, EncodeBuf, Encoder};
use tonic::codegen::{Bytes, http};

/// What a call passing a stream on sends: a message, or that the stream it
/// passes on failed, which fails the call.
#[derive(Debug)]
pub enum Passed<M> {
    Message(M),
    Failed,
}

/// Why a stream passed on failed, once it has; nothing when it ended where
/// its sender ended it. It also tells the passing on when the call it
/// passes to has answered its end ([`failing`]): then nothing more of the
/// stream is passed on.
pub struct Failed(oneshot::Receiver<Status>, Option<oneshot::Sender<()>>);

impl Failed {
    /// What the stream failed with, if it has failed by now: what a call
    /// that failed for it answers in place of its own failure.
    pub fn now(&mut self) -> Option<Status> {
        self.0.try_recv().ok()
    }
}

/// Passes what `incoming` carries, each message through `each` (which may
/// drop one), to `send`, the request of a call made with a FailingCodec.
/// When `incoming` stops any other way than at its end, the call is sent
/// Failed and what the stream failed with is in the returned `Failed`; the
/// request is never ended. Once that call has answered its end (its answers
/// read to their end through [`failing`]), its request is ended where it
/// stands and nothing more of `incoming` is passed on: what a caller sends
/// after its call is over never reaches the next call's connection.
pub fn pass_on<T, U, S, F>(incoming: S, mut each: F, send: mpsc::Sender<Passed<U>>) -> Failed
where
    S: Stream<Item = Result<T, Status>> + Send + 'static,
    F: FnMut(T) -> Option<U> + Send + 'static,
    T: Send + 'static,
    U: Send + 'static,
{
    let (fail, failed) = oneshot::channel();
    let (over_told, mut over) = oneshot::channel::<()>();
    tokio::spawn(async move {
        let mut incoming = Box::pin(incoming);
        // Listened to while the answers may still end: one dropped before
        // their end (the caller gone) says nothing, and the stream goes on
        // as before, to fail the next call where it fails.
        let mut listening = true;
        loop {
            let piece = tokio::select! {
                biased;
                ended = &mut over, if listening => match ended {
                    Ok(()) => return,
                    Err(_) => {
                        listening = false;
                        continue;
                    }
                },
                piece = incoming.next() => piece,
            };
            let Some(piece) = piece else {
                return;
            };
            match piece {
                Ok(piece) => {
                    if let Some(passed) = each(piece)
                        && send.send(Passed::Message(passed)).await.is_err()
                    {
                        return;
                    }
                }
                Err(status) => {
                    let _ = fail.send(answered(status));
                    let _ = send.send(Passed::Failed).await;
                    send.closed().await;
                    return;
                }
            }
        }
    });
    Failed(failed, Some(over_told))
}

/// What an operation whose stream failed answers: a caller that cancelled
/// its own stream left it, which is no failure of the operation (CANCELLED);
/// any other way a stream fails is answered as it failed.
fn answered(status: Status) -> Status {
    match std::error::Error::source(&status).is_some_and(|source| source.is::<CallerCancelled>()) {
        true => Status::cancelled("the caller cancelled its stream before its end"),
        false => status,
    }
}

/// The answers of a call whose request was passed on: they come as they
/// are, unless the request failed first; then what it failed with comes in
/// their place, and nothing after it.
pub fn failing<A, S>(answers: S, failed: Failed) -> Failing<A>
where
    S: Stream<Item = Result<A, Status>> + Send + 'static,
{
    Failing {
        answers: Box::pin(answers),
        failed: Some(failed.0),
        answered: failed.1,
        done: false,
    }
}

pub struct Failing<A> {
    answers: Pin<Box<dyn Stream<Item = Result<A, Status>> + Send>>,
    failed: Option<oneshot::Receiver<Status>>,
    /// Told once the answers have ended, at their end or at an error: the
    /// passing on then ends the request it passes to.
    answered: Option<oneshot::Sender<()>>,
    done: bool,
}

impl<A> Stream for Failing<A> {
    type Item = Result<A, Status>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        if self.done {
            return Poll::Ready(None);
        }
        if let Some(failed) = self.failed.as_mut() {
            match Pin::new(failed).poll(cx) {
                Poll::Ready(Ok(status)) => {
                    self.done = true;
                    return Poll::Ready(Some(Err(status)));
                }
                Poll::Ready(Err(_)) => self.failed = None,
                Poll::Pending => {}
            }
        }
        let answer = self.answers.as_mut().poll_next(cx);
        // An error is an end too: tonic sends it as the trailers and never
        // asks for more.
        if let Poll::Ready(None | Some(Err(_))) = answer
            && let Some(answered) = self.answered.take()
        {
            let _ = answered.send(());
        }
        answer
    }
}

/// A codec that sends `Passed` messages with `C`: Failed is refused by its
/// encoder, which fails the call (hyper resets it, not with CANCEL).
#[derive(Debug, Clone, Default)]
pub struct FailingCodec<C>(pub C);

pub struct FailingEncoder<E>(E);

impl<C: Codec> Codec for FailingCodec<C> {
    type Encode = Passed<C::Encode>;
    type Decode = C::Decode;
    type Encoder = FailingEncoder<C::Encoder>;
    type Decoder = C::Decoder;

    fn encoder(&mut self) -> Self::Encoder {
        FailingEncoder(self.0.encoder())
    }

    fn decoder(&mut self) -> Self::Decoder {
        self.0.decoder()
    }
}

impl<E: Encoder<Error = Status>> Encoder for FailingEncoder<E> {
    type Item = Passed<E::Item>;
    type Error = Status;

    fn encode(&mut self, item: Self::Item, buf: &mut EncodeBuf<'_>) -> Result<(), Status> {
        match item {
            Passed::Message(message) => self.0.encode(message, buf),
            Passed::Failed => Err(Status::aborted(
                "the stream this call passes on failed before its end",
            )),
        }
    }
}

/// A server's service whose callers' request streams end only where their
/// senders end them: a body its caller reset with CANCEL fails (ABORTED)
/// where tonic would read it as the stream's end.
#[derive(Debug, Clone)]
pub struct CutIsFailure<S>(pub S);

impl<S: tonic::server::NamedService> tonic::server::NamedService for CutIsFailure<S> {
    const NAME: &'static str = S::NAME;
}

impl<S> tower::Service<http::Request<tonic::body::Body>> for CutIsFailure<S>
where
    S: tower::Service<http::Request<tonic::body::Body>>,
{
    type Response = S::Response;
    type Error = S::Error;
    type Future = S::Future;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), S::Error>> {
        self.0.poll_ready(cx)
    }

    fn call(&mut self, request: http::Request<tonic::body::Body>) -> S::Future {
        self.0
            .call(request.map(|body| tonic::body::Body::new(Uncancelled(body))))
    }
}

struct Uncancelled(tonic::body::Body);

/// What the ABORTED a caller's cancel is read as carries, so that the
/// operation it fails answers CANCELLED (`answered`) while the body below it
/// still fails, never ends.
#[derive(Debug)]
struct CallerCancelled;

impl std::fmt::Display for CallerCancelled {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the caller cancelled its stream")
    }
}

impl std::error::Error for CallerCancelled {}

fn caller_cancelled() -> Status {
    let mut status = Status::aborted("the caller cancelled its stream before its end");
    status.set_source(Arc::new(CallerCancelled));
    status
}

/// How long the rest of a request body its call let go is still read: what
/// its caller sent before it learned that the call is over, which comes a
/// round trip after it is. A caller whose input never ends is held this long
/// at each hop, no more.
const READ_TO_THE_END: std::time::Duration = std::time::Duration::from_secs(5);

/// How much of it is read at most, in frames and in bytes: HTTP/2's budget
/// is spent by many streams each leaving a frame or two unread, not by one
/// that sends much, and one that does is let go as before (its reset tells
/// its sender).
const READ_AT_MOST_FRAMES: usize = 64;
const READ_AT_MOST_BYTES: usize = 1 << 20;

/// How many such bodies a process reads at once at most: past it, one is let
/// go as before, which charges only the connection of whoever holds
/// thousands of calls open that way.
const READERS_AT_MOST: usize = 4096;

static READERS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

// program only:
/// Told once the process is told to end ([`end_reading`]): a body still read
/// on is let go then, and none is read on after, so that a server's graceful
/// end never waits on the input of calls already over. The process's stop
/// alone tells it, never one server's own: a server that ends while the
/// process lives leaves the others' reading as it was. Init keeps no such
/// end: its library serves again after one, and its own grace bounds it.
static ENDING: std::sync::LazyLock<tokio_util::sync::CancellationToken> =
    std::sync::LazyLock::new(tokio_util::sync::CancellationToken::new);

/// Ends the reading on of let-go bodies for the rest of the process: called
/// by [`crate::stop_on_signals`]'s stop, before the servers wait for their
/// calls to close.
pub fn end_reading() {
    ENDING.cancel();
}

/// A let-go body read on until `ending` is told, then at its end.
struct Ending<B> {
    body: B,
    ending: Pin<Box<tokio_util::sync::WaitForCancellationFutureOwned>>,
}

impl<B> Ending<B> {
    fn new(body: B, ending: tokio_util::sync::CancellationToken) -> Self {
        Self {
            body,
            ending: Box::pin(ending.cancelled_owned()),
        }
    }
}

impl<B: http_body::Body<Data = Bytes> + Unpin> http_body::Body for Ending<B> {
    type Data = Bytes;
    type Error = B::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, B::Error>>> {
        if self.ending.as_mut().poll(cx).is_ready() {
            return Poll::Ready(None);
        }
        Pin::new(&mut self.body).poll_frame(cx)
    }
}
// :program only

/// A place among [`READERS_AT_MOST`] readers of `readers`, given back when
/// dropped; none when all are taken.
struct Reader(&'static std::sync::atomic::AtomicUsize);

impl Reader {
    fn of(readers: &'static std::sync::atomic::AtomicUsize, most: usize) -> Option<Self> {
        readers
            .try_update(
                std::sync::atomic::Ordering::AcqRel,
                std::sync::atomic::Ordering::Acquire,
                |reading| (reading < most).then_some(reading + 1),
            )
            .ok()
            .map(|_| Self(readers))
    }
}

impl Drop for Reader {
    fn drop(&mut self) {
        self.0.fetch_sub(1, std::sync::atomic::Ordering::AcqRel);
    }
}

/// Reads `rest` on, letting what it carries go, until its end, a failure,
/// [`READ_AT_MOST_FRAMES`] or [`READ_AT_MOST_BYTES`]: how many frames it read.
async fn read_on<B>(mut rest: B) -> usize
where
    B: http_body::Body<Data = Bytes> + Unpin,
{
    let (mut frames, mut bytes) = (0, 0);
    while frames < READ_AT_MOST_FRAMES && bytes < READ_AT_MOST_BYTES {
        let Some(Ok(frame)) =
            std::future::poll_fn(|cx| http_body::Body::poll_frame(Pin::new(&mut rest), cx)).await
        else {
            break;
        };
        frames += 1;
        bytes += frame.data_ref().map_or(0, Bytes::len);
    }
    frames
}

/// A request body its call lets go before its end is still read to it, and
/// what it carries let go, within [`READ_TO_THE_END`] and the bounds above:
/// HTTP/2 charges a frame of a stream nobody reads to the connection that all
/// the calls after it share, and ends that connection once enough of them
/// are left unread (public 3096).
impl Drop for Uncancelled {
    fn drop(&mut self) {
        if http_body::Body::is_end_stream(&self.0) {
            return;
        }
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return;
        };
        // program only:
        if ENDING.is_cancelled() {
            return;
        }
        // :program only
        let Some(reader) = Reader::of(&READERS, READERS_AT_MOST) else {
            return;
        };
        let rest = std::mem::replace(&mut self.0, tonic::body::Body::empty());
        // program only:
        let rest = Ending::new(rest, ENDING.clone());
        // :program only
        runtime.spawn(async move {
            let _ = tokio::time::timeout(READ_TO_THE_END, read_on(rest)).await;
            drop(reader);
        });
    }
}

impl http_body::Body for Uncancelled {
    type Data = Bytes;
    type Error = Status;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, Status>>> {
        Poll::Ready(match ready!(Pin::new(&mut self.0).poll_frame(cx)) {
            Some(Err(status)) if status.code() == tonic::Code::Cancelled => {
                Some(Err(caller_cancelled()))
            }
            other => other,
        })
    }

    fn is_end_stream(&self) -> bool {
        self.0.is_end_stream()
    }

    fn size_hint(&self) -> http_body::SizeHint {
        self.0.size_hint()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What a copy of this file says beyond its header and its tests,
    /// without its blocks fenced `// program only:` … `// :program only`,
    /// which init has not.
    fn body(file: &str) -> String {
        let start = file
            .lines()
            .take_while(|line| line.starts_with("//!") || line.is_empty())
            .map(|line| line.len() + 1)
            .sum::<usize>();
        let end = file.find("\n#[cfg(test)]").unwrap_or(file.len());
        let (mut fenced, mut closed) = (false, false);
        let mut kept = String::new();
        for line in file[start..end].trim_end().lines() {
            match line.trim() {
                "// program only:" => fenced = true,
                "// :program only" => (fenced, closed) = (false, true),
                _ if fenced => {}
                // The blank line that parts a fenced block from what follows
                // goes with it.
                "" if closed => closed = false,
                _ => {
                    closed = false;
                    kept.push_str(line);
                    kept.push('\n');
                }
            }
        }
        kept
    }

    /// The copy's comparison leaves out program's fenced blocks, and those
    /// alone: a line beside them still counts.
    #[test]
    fn only_program_s_fenced_blocks_are_left_out_of_the_copy() {
        let fenced = "use a;\n\n// program only:\nfn b() {}\n// :program only\n\nfn c() {}\n";
        assert_eq!(body(fenced), "use a;\n\nfn c() {}\n");
    }

    /// A body whose caller holds it open and sends nothing.
    struct Held;

    impl http_body::Body for Held {
        type Data = Bytes;
        type Error = Status;

        fn poll_frame(
            self: Pin<&mut Self>,
            _: &mut Context<'_>,
        ) -> Poll<Option<Result<Frame<Bytes>, Status>>> {
            Poll::Pending
        }
    }

    /// A body of `count` frames of nine bytes.
    struct Frames(usize);

    impl http_body::Body for Frames {
        type Data = Bytes;
        type Error = Status;

        fn poll_frame(
            mut self: Pin<&mut Self>,
            _: &mut Context<'_>,
        ) -> Poll<Option<Result<Frame<Bytes>, Status>>> {
            if self.0 == 0 {
                return Poll::Ready(None);
            }
            self.0 -= 1;
            Poll::Ready(Some(Ok(Frame::data(Bytes::from_static(&[0; 9])))))
        }
    }

    /// A body read on is let go as soon as the process is told to end, not
    /// after its time.
    #[tokio::test]
    async fn a_body_read_on_is_let_go_once_the_process_is_told_to_end() {
        let ending = tokio_util::sync::CancellationToken::new();
        let told = ending.clone();
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            told.cancel();
        });
        tokio::time::timeout(
            std::time::Duration::from_secs(1),
            read_on(Ending::new(Held, ending)),
        )
        .await
        .expect("let go once the process is told to end");
    }

    /// While the process is not ending, a body let go is read on to its end
    /// as before.
    #[tokio::test]
    async fn a_body_let_go_is_read_to_its_end_while_the_process_is_not_ending() {
        let ending = tokio_util::sync::CancellationToken::new();
        assert_eq!(read_on(Ending::new(Frames(3), ending)).await, 3);
    }

    /// The guest cannot use this crate, so init keeps a copy of this file:
    /// the two say the same, header and tests left out.
    #[test]
    fn inits_copy_is_kept_in_step() {
        let init_file = include_str!("../../guest/init/src/passed.rs");
        assert!(
            !init_file.contains("// program only:"),
            "init's copy carries no program-only block"
        );
        assert!(
            !init_file.contains("// :program only"),
            "init's copy carries no program-only block's end"
        );
        let here = body(include_str!("passed.rs"));
        let init = body(init_file);
        assert!(here.starts_with("use "), "the header is left out");
        assert_eq!(
            here, init,
            "guest/init/src/passed.rs says what program/src/passed.rs says"
        );
    }
}
