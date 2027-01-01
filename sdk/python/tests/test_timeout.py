"""A wait given a timeout: given up with Python's own TimeoutError once the time has passed since the call was made,
in the asyncio client and the blocking one, having read what it waits on at least once; only the wait ends, and what
was asked goes on. A timeout is a timedelta, as every other length of time; none is no limit."""

from __future__ import annotations

import asyncio
import threading
import time
from collections.abc import Callable, Iterator
from datetime import timedelta

import grpc
import pytest

import virtax
from virtax._proto.virtax.cluster import cluster_pb2 as cluster_model
from virtax._proto.virtax.control import cluster_pb2
from virtax._proto.virtax.machine import model_pb2

from .fake import serving

SHORT = timedelta(milliseconds=500)
NOTHING = timedelta(0)

DISK = "virtax.control.disk.Disk"
POINT = "virtax.control.point.Point"


@pytest.fixture
def held() -> Iterator[threading.Event]:
    let_go = threading.Event()
    yield let_go
    let_go.set()


def holding(let_go: threading.Event, answer: object) -> Callable[[bytes, grpc.ServicerContext], object]:
    """A wait the stand-in never ends until let go."""

    def hold(request: bytes, context: grpc.ServicerContext) -> object:
        let_go.wait(30)
        return answer

    return hold


def given_up(raised: BaseException) -> None:
    assert type(raised) is TimeoutError, type(raised)
    assert "what was asked goes on" in str(raised), str(raised)


def test_a_disk_waited_for_with_a_timeout_is_given_up_with_timeout_error(held: threading.Event) -> None:
    with serving() as (fake, at), virtax.Client(at) as client:
        fake.answer(f"{DISK}/Get", model_pb2.Disk(id="dsk_1"))
        fake.answer(f"{DISK}/Ready", holding(held, model_pb2.Disk(id="dsk_1", ready=True)))
        started = time.monotonic()
        with pytest.raises(TimeoutError) as raised:
            client.disk.ready("dsk_1", timeout=SHORT)
        given_up(raised.value)
        assert SHORT.total_seconds() <= time.monotonic() - started < SHORT.total_seconds() + 2
        assert len(fake.called(f"{DISK}/Get")) == 1, "read once before it waits"


def test_a_timeout_of_nothing_reads_once_and_answers_what_is_there() -> None:
    with serving() as (fake, at), virtax.Client(at) as client:
        fake.answer(f"{DISK}/Get", model_pb2.Disk(id="dsk_1", ready=True))
        assert client.disk.ready("dsk_1", timeout=NOTHING).ready
        assert fake.called(f"{DISK}/Ready") == [], "a disk read ready needs no wait"
        fake.answer(f"{DISK}/Get", model_pb2.Disk(id="dsk_1"))
        with pytest.raises(TimeoutError):
            client.disk.ready("dsk_1", timeout=NOTHING)
        assert fake.called(f"{DISK}/Ready") == [], "no time is left to wait in"


def test_what_was_asked_goes_on_and_is_asked_once(held: threading.Event) -> None:
    async def run() -> None:
        with serving() as (fake, at):
            async with virtax.AsyncClient(at) as client:
                fake.answer(f"{DISK}/Create", model_pb2.Disk(id="dsk_2"))
                fake.answer(f"{DISK}/Get", model_pb2.Disk(id="dsk_2"))
                fake.answer(f"{DISK}/Ready", holding(held, model_pb2.Disk(id="dsk_2", ready=True)))
                with pytest.raises(TimeoutError) as raised:
                    await client.disk.create(1 << 30, wait=True, timeout=SHORT)
                given_up(raised.value)
                assert len(fake.called(f"{DISK}/Create")) == 1
                assert fake.called(f"{DISK}/Remove") == [], "nothing asked is undone"

    asyncio.run(run())


def test_a_point_waited_for_with_a_timeout_is_given_up_too(held: threading.Event) -> None:
    async def run() -> None:
        with serving() as (fake, at):
            async with virtax.AsyncClient(at) as client:
                fake.answer(f"{POINT}/Get", model_pb2.Point(id="pnt_1"))
                fake.answer(f"{POINT}/Ready", holding(held, model_pb2.Point(id="pnt_1", ready=True)))
                with pytest.raises(TimeoutError) as raised:
                    await asyncio.wait_for(client.point.ready("pnt_1", timeout=SHORT), 5)
                given_up(raised.value)

    asyncio.run(run())


def test_a_drain_waited_on_with_a_timeout_is_given_up_and_the_drain_goes_on() -> None:
    def member(membership: int) -> cluster_model.Member:
        one = cluster_model.Member(membership=membership)  # type: ignore[arg-type]
        one.node.worker.name = "worker-1"
        one.node.worker.at = "10.0.0.1"
        return one

    with serving() as (fake, at), virtax.Client(at) as client:
        fake.answer("virtax.control.cluster.Cluster/Drain", member(cluster_model.MEMBERSHIP_DRAINING))
        fake.answer(
            "virtax.control.cluster.Cluster/Node",
            cluster_pb2.NodeAnswer(member=member(cluster_model.MEMBERSHIP_DRAINING)),
        )
        with pytest.raises(TimeoutError) as raised:
            client.cluster.drain("worker-1", wait=True, timeout=SHORT)
        given_up(raised.value)
        assert len(fake.called("virtax.control.cluster.Cluster/Drain")) == 1
        assert fake.called("virtax.control.cluster.Cluster/Undrain") == []


def test_a_timeout_is_a_timedelta_and_none_below_nothing() -> None:
    with serving() as (fake, at), virtax.Client(at) as client:
        with pytest.raises(TypeError, match=r"timeout must be a datetime\.timedelta"):
            client.disk.ready("dsk_1", timeout=1.5)  # type: ignore[arg-type]
        with pytest.raises(ValueError, match="timeout cannot be below nothing"):
            client.disk.create(1 << 30, wait=True, timeout=timedelta(seconds=-1))
        with pytest.raises(TypeError):
            client.machine.until("mch_1", "running", timeout=3)  # type: ignore[arg-type]
        assert [name for name, _, _ in fake.calls if "Disk" in name or "Machine" in name] == [], (
            "refused before it is sent"
        )


def _running(client: virtax.Client) -> virtax.Placed:
    arrival = client.machine.create(client.image.oci("docker.io/library/python:3.12-alpine"), wait=True)
    assert isinstance(arrival, virtax.Arrived), arrival
    return arrival.machine


def test_until_a_phase_nobody_brings_is_given_up_once_its_time_has_passed(control: str) -> None:
    with virtax.Client(control) as client:
        machine = _running(client)
        started = time.monotonic()
        with pytest.raises(TimeoutError) as raised:
            client.machine.until(machine, "stopped", timeout=SHORT)
        given_up(raised.value)
        assert SHORT.total_seconds() <= time.monotonic() - started < SHORT.total_seconds() + 2
        assert client.machine.get(machine).phase == "running"


def test_until_with_a_timeout_of_nothing_reads_the_machine_once(control: str) -> None:
    async def run() -> None:
        async with virtax.AsyncClient(control) as client:
            arrival = await client.machine.create(
                await client.image.oci("docker.io/library/python:3.12-alpine"), wait=True
            )
            assert isinstance(arrival, virtax.Arrived)
            here = await client.machine.until(arrival.machine, "running", timeout=NOTHING)
            assert here.phase == "running"
            started = time.monotonic()
            with pytest.raises(TimeoutError):
                await client.machine.until(arrival.machine, "stopped", timeout=NOTHING)
            assert time.monotonic() - started < 1

    asyncio.run(run())


def test_a_lifecycle_wait_given_up_leaves_what_was_asked_to_go_on(control: str) -> None:
    with virtax.Client(control) as client:
        machine = _running(client)
        try:
            ended = client.machine.stop(machine, force=True, wait=True, timeout=NOTHING)
            assert isinstance(ended, virtax.Arrived), "a first read that shows it stopped answers it"
        except TimeoutError:
            pass
        assert client.machine.until(machine, "stopped", timeout=timedelta(seconds=10)).phase == "stopped"


def test_an_image_waited_for_with_a_timeout_is_given_up_and_its_disk_stays(held: threading.Event) -> None:
    with serving() as (fake, at), virtax.Client(at) as client:
        fake.answer(f"{DISK}/FromImage", model_pb2.Disk(id="dsk_3"))
        fake.answer(f"{DISK}/Get", model_pb2.Disk(id="dsk_3"))
        fake.answer(f"{DISK}/Ready", holding(held, model_pb2.Disk(id="dsk_3", ready=True)))
        with pytest.raises(TimeoutError) as raised:
            client.image.oci("docker.io/library/nginx:1.29", timeout=SHORT)
        given_up(raised.value)
        assert len(fake.called(f"{DISK}/FromImage")) == 1
        assert fake.called(f"{DISK}/Remove") == [], "the disk it made stays"


def test_a_call_that_makes_several_things_has_one_timeout_for_the_whole(held: threading.Event) -> None:
    """image.point waits for the point, then for its boot disk's copy: the two waits share one deadline."""
    step = SHORT.total_seconds() * 0.6

    def slowly_ready(request: bytes, context: grpc.ServicerContext) -> object:
        time.sleep(step)
        point = model_pb2.Point(id="pnt_2", ready=True)
        point.disks.add(name="boot", disk="dsk_4")
        return point

    with serving() as (fake, at), virtax.Client(at) as client:
        fake.answer(f"{POINT}/Get", model_pb2.Point(id="pnt_2"))
        fake.answer(f"{POINT}/Ready", slowly_ready)
        fake.answer(f"{DISK}/Copy", model_pb2.Disk(id="dsk_5"))
        fake.answer(f"{DISK}/Get", model_pb2.Disk(id="dsk_5"))
        fake.answer(f"{DISK}/Ready", holding(held, model_pb2.Disk(id="dsk_5", ready=True)))
        started = time.monotonic()
        with pytest.raises(TimeoutError):
            client.image.point("pnt_2", timeout=SHORT)
        took = time.monotonic() - started
        assert len(fake.called(f"{DISK}/Copy")) == 1, "the copy was asked within the time"
        assert took < SHORT.total_seconds() + step * 0.75, f"{took:.2f} s: the copy's wait had a deadline of its own"


def test_a_timeout_given_to_a_call_that_is_not_waited_on_is_refused() -> None:
    with serving() as (fake, at), virtax.Client(at) as client:
        with pytest.raises(ValueError, match="a timeout is for a call that is waited on"):
            client.disk.create(1 << 30, timeout=SHORT)
        with pytest.raises(ValueError, match="a timeout is for a call that is waited on"):
            client.machine.stop("mch_1", force=True, timeout=SHORT)
        with pytest.raises(ValueError, match="a timeout is for a call that is waited on"):
            client.cluster.drain("worker-1", timeout=SHORT)
        sent = [name for name, _, _ in fake.calls if "Disk" in name or "Machine" in name or "Drain" in name]
        assert sent == [], "refused before anything is sent"
