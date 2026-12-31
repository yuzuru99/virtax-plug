"""The API reached from the outside over TLS: the SDK's own look at its certificate, when the API is slow to answer,
judges as the connection does, and never says "not trusted" of a certificate the connection takes. Two such on some
Pythons: a certificate of the cluster's own CA with no authority key identifier, as the leaf certificates of clusters
made before such keys were given have (Python 3.13 turned on X.509 strict checks in its default TLS context), and one
whose roots are an intermediate CA, not self-signed (Python takes such an anchor by default only from 3.13)."""

from __future__ import annotations

import asyncio
import contextlib
import pathlib
import shutil
import ssl
import subprocess
from collections.abc import AsyncIterator, Iterator

import grpc
import pytest

import virtax
from virtax._dial import dialing
from virtax._proto.virtax.machine import model_pb2

EC = ("-newkey", "ec", "-pkeyopt", "ec_paramgen_curve:P-256", "-nodes")


@pytest.fixture
def signed(tmp_path: pathlib.Path) -> pathlib.Path:
    """Made with openssl: a root CA (ca.pem); a leaf for localhost it signed with no authority key identifier
    (leaf.pem); an intermediate CA it signed (intermediate.pem) and a leaf for localhost the intermediate signed
    (below.pem, and below-chain.pem with the intermediate after it); and a CA that signed none of them (other.pem)."""

    if shutil.which("openssl") is None:
        pytest.skip("openssl is not installed, and these tests make their certificates with it")

    def run(*arguments: str) -> str:
        return subprocess.run(["openssl", *arguments], cwd=tmp_path, check=True, capture_output=True, text=True).stdout

    def authority(name: str, subject: str) -> None:
        run("req", "-x509", *EC, "-keyout", f"{name}.key", "-out", f"{name}.pem", "-days", "2", "-subj", subject)

    def sign(name: str, subject: str, by: str, extensions: str) -> None:
        (tmp_path / f"{name}.ext").write_text(extensions)
        run("req", *EC, "-keyout", f"{name}.key", "-out", f"{name}.csr", "-subj", subject)
        run(
            "x509", "-req", "-in", f"{name}.csr", "-CA", f"{by}.pem", "-CAkey", f"{by}.key", "-CAcreateserial",
            "-out", f"{name}.pem", "-days", "2", "-extfile", f"{name}.ext",
        )  # fmt: skip

    leaf = "subjectAltName=DNS:localhost\nbasicConstraints=CA:FALSE\n"
    authority("ca", "/CN=cluster-ca")
    authority("other", "/CN=another-ca")
    sign("leaf", "/CN=localhost", "ca", leaf + "subjectKeyIdentifier=none\nauthorityKeyIdentifier=none\n")
    sign(
        "intermediate",
        "/CN=cluster-intermediate",
        "ca",
        "basicConstraints=critical,CA:TRUE\nkeyUsage=critical,keyCertSign,cRLSign\n"
        "subjectKeyIdentifier=hash\nauthorityKeyIdentifier=keyid\n",
    )
    sign("below", "/CN=localhost", "intermediate", leaf + "authorityKeyIdentifier=keyid\n")
    (tmp_path / "below-chain.pem").write_bytes(
        (tmp_path / "below.pem").read_bytes() + (tmp_path / "intermediate.pem").read_bytes()
    )
    shown = run("x509", "-in", "leaf.pem", "-noout", "-text")
    assert "Authority Key Identifier" not in shown, "the leaf has none, as the cluster's older ones"
    return tmp_path


@contextlib.contextmanager
def outside(port: int, roots: bytes) -> Iterator[None]:
    before = (dialing.outside_port, dialing.outside_roots)
    dialing.outside_port, dialing.outside_roots = port, roots
    try:
        yield
    finally:
        dialing.outside_port, dialing.outside_roots = before


@contextlib.asynccontextmanager
async def answering(chain: pathlib.Path, key: pathlib.Path) -> AsyncIterator[int]:
    """The API, answering a network's get: its port."""

    def get(request: bytes, context: object) -> bytes:
        return model_pb2.Network(id="net_n1", name="office").SerializeToString()

    handler = grpc.method_handlers_generic_handler(
        "virtax.control.network.Network",
        {"Get": grpc.unary_unary_rpc_method_handler(get)},
    )
    server = grpc.aio.server()
    server.add_generic_rpc_handlers((handler,))
    port = server.add_secure_port("127.0.0.1:0", grpc.ssl_server_credentials([(key.read_bytes(), chain.read_bytes())]))
    await server.start()
    try:
        yield port
    finally:
        await server.stop(None)


@contextlib.asynccontextmanager
async def silent(chain: pathlib.Path, key: pathlib.Path) -> AsyncIterator[int]:
    """The API, completing TLS and then saying nothing: its port."""

    context = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
    context.load_cert_chain(chain, key)
    context.set_alpn_protocols(["h2"])
    held: list[asyncio.StreamWriter] = []

    async def hold(_: asyncio.StreamReader, writer: asyncio.StreamWriter) -> None:
        held.append(writer)

    server = await asyncio.start_server(hold, "127.0.0.1", 0, ssl=context)
    try:
        yield server.sockets[0].getsockname()[1]
    finally:
        for writer in held:
            writer.close()
        server.close()


TAKEN = [
    ("leaf.pem", "leaf.key", "ca.pem"),
    ("below-chain.pem", "below.key", "intermediate.pem"),
    ("below.pem", "below.key", "intermediate.pem"),
]
CASES = ["no authority key identifier", "intermediate as roots, chain served", "intermediate as roots, leaf alone"]


@pytest.mark.parametrize(("chain", "key", "roots"), TAKEN, ids=CASES)
def test_the_connection_takes_the_certificate(signed: pathlib.Path, chain: str, key: str, roots: str) -> None:
    async def run() -> None:
        async with answering(signed / chain, signed / key) as port:
            with outside(port, (signed / roots).read_bytes()):
                async with virtax.AsyncClient("https://localhost") as client:
                    network = await asyncio.wait_for(client.network.get("net_n1"), 10)
                    assert network.name == "office"

    asyncio.run(run())


@pytest.mark.parametrize(("chain", "key", "roots"), TAKEN, ids=CASES)
def test_a_slow_api_is_not_said_to_show_an_untrusted_certificate_the_connection_takes(
    signed: pathlib.Path, chain: str, key: str, roots: str
) -> None:
    """After the API's first second of silence the SDK looks at the certificate to say why, and must find nothing
    wrong with one the connection takes. The call goes on waiting."""

    async def run() -> None:
        async with silent(signed / chain, signed / key) as port:
            with outside(port, (signed / roots).read_bytes()):
                async with virtax.AsyncClient("https://localhost") as client:
                    with pytest.raises(asyncio.TimeoutError):
                        await asyncio.wait_for(client.network.get("net_n1"), 3)

    asyncio.run(run())


def test_a_slow_api_whose_certificate_no_trusted_ca_signed_is_still_said_untrusted(signed: pathlib.Path) -> None:
    """The look still says why where it should: a certificate of a CA the client does not trust is refused as such."""

    async def run() -> None:
        async with silent(signed / "leaf.pem", signed / "leaf.key") as port:
            with outside(port, (signed / "other.pem").read_bytes()):
                async with virtax.AsyncClient("https://localhost") as client:
                    with pytest.raises(virtax.Unavailable) as refused:
                        await asyncio.wait_for(client.network.get("net_n1"), 10)
                    assert isinstance(refused.value.failure, virtax.CertificateRefused), refused.value.failure

    asyncio.run(run())
