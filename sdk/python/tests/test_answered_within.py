"""A call whose answer is due at once is answered within its bound, or fails as its connection lost and is given up,
on a stand-in that takes the call and then says nothing on its stream while the connection lives. An upload has the
bound from the last piece it sent; a call that waits by design has none of its own. The bound is 60 s; the tests
lower it to half a second."""

from __future__ import annotations

import asyncio
import threading
import time
from collections.abc import AsyncIterator, Callable, Iterator
from typing import TypeVar

import grpc
import pytest
from google.protobuf.message import Message

import virtax
from virtax._async import _wire as asyncio_wire
from virtax._proto.virtax.control import fs_pb2, inside_pb2
from virtax._proto.virtax.machine import model_pb2
from virtax._sync import _wire as blocking_wire

from . import fake as stand_in
from .fake import Fake, serving

T = TypeVar("T")

BOUND = 0.5
GET = "virtax.control.disk.Disk/Get"
READY = "virtax.control.disk.Disk/Ready"
WRITE = "virtax.control.fs.Fs/Write"
READ = "virtax.control.fs.Fs/Read"


@pytest.fixture(autouse=True)
def bound(monkeypatch: pytest.MonkeyPatch) -> None:
    monkeypatch.setattr(blocking_wire, "ANSWERED_WITHIN", BOUND, raising=False)
    monkeypatch.setattr(asyncio_wire, "ANSWERED_WITHIN", BOUND, raising=False)
    monkeypatch.setattr(stand_in, "STREAMING", stand_in.STREAMING | {READ})


@pytest.fixture
def held() -> Iterator[threading.Event]:
    """Let go at the end of the test, so that the stand-in's held handlers end with it."""
    let_go = threading.Event()
    yield let_go
    let_go.set()


def holding(let_go: threading.Event) -> Callable[[bytes, grpc.ServicerContext], object]:
    """A handler that takes the call and says nothing on its stream until let go; the connection lives meanwhile."""

    def hold(request: bytes, context: grpc.ServicerContext) -> object:
        let_go.wait(30)
        return model_pb2.Disk(id="dsk_1")

    return hold


def within(seconds: float, work: Callable[[], T]) -> T:
    """WORK's answer or failure, done on a thread of its own; a failure of the test when it has not ended within
    SECONDS, which is what a call that is never given up does."""
    ended: list[tuple[bool, object]] = []

    def run() -> None:
        try:
            ended.append((True, work()))
        except BaseException as failed:
            ended.append((False, failed))

    thread = threading.Thread(target=run, daemon=True)
    thread.start()
    thread.join(seconds)
    assert ended, f"still waiting after {seconds} s: the call was never given up"
    done, value = ended[0]
    if not done:
        raise value  # type: ignore[misc]
    return value  # type: ignore[return-value]


def lost(failed: BaseException) -> None:
    assert isinstance(failed, virtax.Unavailable), failed
    assert isinstance(failed.failure, virtax.ConnectionLost), failed.failure
    assert "did not answer within" in str(failed), str(failed)


def test_a_call_whose_stream_is_held_unheard_fails_as_its_connection_lost(held: threading.Event) -> None:
    with serving() as (fake, at), virtax.Client(at) as client:
        fake.answer(GET, holding(held))
        started = time.monotonic()
        with pytest.raises(virtax.Unavailable) as failed:
            within(5, lambda: client.disk.get("dsk_1"))
        lost(failed.value)
        assert BOUND <= time.monotonic() - started < BOUND + 2
        assert len(fake.called(GET)) == 1, "given up, not made again"


def test_the_asyncio_client_gives_it_up_too(held: threading.Event) -> None:
    async def run() -> None:
        with serving() as (fake, at):
            async with virtax.AsyncClient(at) as client:
                fake.answer(GET, holding(held))
                with pytest.raises(virtax.Unavailable) as failed:
                    await asyncio.wait_for(client.disk.get("dsk_1"), 5)
                lost(failed.value)
                fake.answer(GET, model_pb2.Disk(id="dsk_2"))
                assert (await client.disk.get("dsk_2")).id == "dsk_2", "the client goes on with its next call"

    asyncio.run(run())


def test_a_call_that_waits_by_design_has_no_bound_of_its_own(held: threading.Event) -> None:
    async def run() -> None:
        with serving() as (fake, at):
            async with virtax.AsyncClient(at) as client:
                fake.answer(READY, holding(held))
                with pytest.raises(asyncio.TimeoutError):
                    await asyncio.wait_for(client.disk.ready("dsk_1"), BOUND * 4)

    asyncio.run(run())


def unread(let_go: threading.Event) -> Callable[[Iterator[bytes], grpc.ServicerContext], fs_pb2.Entry]:
    """An upload's handler that reads its first piece and then nothing more, and never answers until let go."""

    def take(requests: Iterator[bytes], context: grpc.ServicerContext) -> fs_pb2.Entry:
        next(requests)
        let_go.wait(30)
        return fs_pb2.Entry()

    return take


def test_an_upload_held_unheard_after_its_last_piece_fails_as_its_connection_lost(held: threading.Event) -> None:
    with serving() as (fake, at), virtax.Client(at) as client:
        fake.sent_in(WRITE, unread(held))
        with pytest.raises(virtax.Unavailable) as failed:
            within(5, lambda: client.fs.write("mch_1", "/f", b"abc"))
        lost(failed.value)


def taken(fake: Fake) -> Callable[[Iterator[bytes], grpc.ServicerContext], fs_pb2.Entry]:
    def take(requests: Iterator[bytes], context: grpc.ServicerContext) -> fs_pb2.Entry:
        got = b"".join(fs_pb2.WriteRequest.FromString(one).chunk.bytes for one in requests)
        return fs_pb2.Entry(path=b"/f", size=len(got))

    return take


def test_an_upload_whose_pieces_come_slowly_is_not_given_up() -> None:
    """The bound runs from the last piece sent: time the caller takes to give the next piece is the caller's own."""

    async def run() -> None:
        async def slowly() -> AsyncIterator[bytes]:
            for piece in (b"ab", b"cd", b"ef"):
                await asyncio.sleep(BOUND * 2)
                yield piece

        with serving() as (fake, at):
            fake.sent_in(WRITE, taken(fake))
            async with virtax.AsyncClient(at) as client:
                entry = await asyncio.wait_for(client.fs.write("mch_1", "/f", slowly()), 10)
                assert entry.size == 6

    asyncio.run(run())


def a_piece_then_nothing(let_go: threading.Event) -> Callable[[bytes, grpc.ServicerContext], Iterator[object]]:
    def answer(request: bytes, context: grpc.ServicerContext) -> Iterator[object]:
        yield fs_pb2.Read(bytes=b"first")
        let_go.wait(30)

    return answer


def test_a_read_whose_stream_is_held_after_a_piece_fails_as_its_connection_lost(held: threading.Event) -> None:
    with serving() as (fake, at), virtax.Client(at) as client:
        fake.answer(READ, a_piece_then_nothing(held))

        def read() -> list[object]:
            with client.fs.read("mch_1", "/f") as pieces:
                return list(pieces)

        with pytest.raises(virtax.Unavailable) as failed:
            within(5, read)
        lost(failed.value)


def test_the_asyncio_read_gives_it_up_too(held: threading.Event) -> None:
    async def run() -> None:
        with serving() as (fake, at):
            fake.answer(READ, a_piece_then_nothing(held))
            async with virtax.AsyncClient(at) as client:
                pieces = await client.fs.read("mch_1", "/f")
                with pytest.raises(virtax.Unavailable) as failed:
                    async with pieces:
                        await asyncio.wait_for(_all(pieces), 5)
                lost(failed.value)

    asyncio.run(run())


async def _all(items: AsyncIterator[T]) -> list[T]:
    return [item async for item in items]


LOGS = "virtax.control.inside.Inside/Logs"


def a_line_then_nothing(let_go: threading.Event) -> Callable[[bytes, grpc.ServicerContext], Iterator[object]]:
    def answer(request: bytes, context: grpc.ServicerContext) -> Iterator[object]:
        yield inside_pb2.Line(line="first")
        let_go.wait(30)

    return answer


def test_logs_not_followed_are_due_at_once(held: threading.Event) -> None:
    with serving() as (fake, at), virtax.Client(at) as client:
        fake.answer(LOGS, a_line_then_nothing(held))

        def read() -> list[object]:
            with client.inside.logs("mch_1") as lines:
                return list(lines)

        with pytest.raises(virtax.Unavailable) as failed:
            within(5, read)
        lost(failed.value)


def test_logs_followed_wait_by_design(held: threading.Event) -> None:
    async def run() -> None:
        with serving() as (fake, at):
            fake.answer(LOGS, a_line_then_nothing(held))
            async with virtax.AsyncClient(at) as client:
                lines = await client.inside.logs("mch_1", follow=True)
                async with lines:
                    assert (await lines.__anext__()).line == "first"
                    with pytest.raises(asyncio.TimeoutError):
                        await asyncio.wait_for(lines.__anext__(), BOUND * 4)

    asyncio.run(run())


EXEC = "virtax.control.inside.Inside/Exec"


def never_begun(let_go: threading.Event) -> Callable[[Iterator[bytes], grpc.ServicerContext], Iterator[Message]]:
    """A call both ways the stand-in takes and never begins: no headers, nothing answered."""

    def answer(requests: Iterator[bytes], context: grpc.ServicerContext) -> Iterator[Message]:
        next(requests)
        let_go.wait(30)
        return iter(())

    return answer


def begun_then_silent(let_go: threading.Event) -> Callable[[Iterator[bytes], grpc.ServicerContext], Iterator[Message]]:
    """A call both ways that begins at once, and then says nothing until let go, as a command that runs long."""

    def answer(requests: Iterator[bytes], context: grpc.ServicerContext) -> Iterator[Message]:
        next(requests)
        context.send_initial_metadata(())
        let_go.wait(30)
        return iter(())

    return answer


def test_a_call_both_ways_that_never_begins_fails_as_its_connection_lost(held: threading.Event) -> None:
    with serving() as (fake, at), virtax.Client(at) as client:
        fake.both_ways(EXEC, never_begun(held))
        with pytest.raises(virtax.Unavailable) as failed:
            within(5, lambda: client.inside.exec("mch_1", ["sleep", "600"]))
        lost(failed.value)


def test_the_asyncio_call_both_ways_must_begin_too(held: threading.Event) -> None:
    async def run() -> None:
        with serving() as (fake, at):
            fake.both_ways(EXEC, never_begun(held))
            async with virtax.AsyncClient(at) as client:
                with pytest.raises(virtax.Unavailable) as failed:
                    await asyncio.wait_for(client.inside.exec("mch_1", ["sleep", "600"]), 5)
                lost(failed.value)

    asyncio.run(run())


def test_a_call_both_ways_once_begun_has_no_bound(held: threading.Event) -> None:
    async def run() -> None:
        with serving() as (fake, at):
            fake.both_ways(EXEC, begun_then_silent(held))
            async with virtax.AsyncClient(at) as client:
                command = await asyncio.wait_for(client.inside.exec("mch_1", ["sleep", "600"]), 5)
                async with command:
                    with pytest.raises(asyncio.TimeoutError):
                        await asyncio.wait_for(command.__anext__(), BOUND * 4)

    asyncio.run(run())


def test_a_stream_due_at_once_is_watched_by_one_thread_however_many_pieces(monkeypatch: pytest.MonkeyPatch) -> None:
    started: list[str] = []
    start = threading.Thread.start

    def counted(thread: threading.Thread) -> None:
        target = getattr(thread, "_target", None)
        if getattr(target, "__name__", "") == "_watch":
            started.append(thread.name)
        start(thread)

    monkeypatch.setattr(threading.Thread, "start", counted)

    def pieces(request: bytes, context: grpc.ServicerContext) -> Iterator[object]:
        for _ in range(50):
            yield fs_pb2.Read(bytes=b"x")

    with serving() as (fake, at), virtax.Client(at) as client:
        fake.answer(READ, pieces)
        with client.fs.read("mch_1", "/f") as read:
            assert len(list(read)) == 50
    assert len(started) == 1, started


CALL = "virtax.control.inside.Inside/Call"


def answered_late(after: float) -> Callable[[Iterator[bytes], grpc.ServicerContext], Iterator[Message]]:
    """A guest service's operation of one answer that sends its headers with its answer, long after the bound."""

    def answer(requests: Iterator[bytes], context: grpc.ServicerContext) -> Iterator[Message]:
        next(requests)
        time.sleep(after)
        yield inside_pb2.Chunk(bytes=b"done")

    return answer


def test_a_guest_call_waits_by_design_however_long_its_operation_takes() -> None:
    async def run() -> None:
        with serving() as (fake, at):
            fake.both_ways(CALL, answered_late(BOUND * 4))
            async with virtax.AsyncClient(at) as client:
                started = time.monotonic()
                call = await asyncio.wait_for(client.inside.call("mch_1", "backup", "/backup.Backup/Run"), 10)
                async with call:
                    first = await asyncio.wait_for(call.__anext__(), 10)
                assert first.bytes == b"done"
                assert time.monotonic() - started >= BOUND * 4, "it answered when the service was done"

    asyncio.run(run())


def test_the_blocking_guest_call_waits_too() -> None:
    with serving() as (fake, at), virtax.Client(at) as client:
        fake.both_ways(CALL, answered_late(BOUND * 4))

        def call() -> bytes:
            with client.inside.call("mch_1", "backup", "/backup.Backup/Run") as answering:
                return next(iter(answering)).bytes

        assert within(10, call) == b"done"
