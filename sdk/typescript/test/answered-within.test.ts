import { afterEach, expect, test } from "bun:test";
import * as grpc from "@grpc/grpc-js";
import { connect, VirtaxError, type Client } from "virtax";
import { answerWithinUpTo, bunSays, dialWith, waitsByDesign } from "../src/internal/wire.js";
import { fake, type Fake, type Handlers } from "../src/testing/fake.js";

// The bound is 60 s; here it is 400 ms, so that a call lost unheard fails within a test. Each stand-in method that
// never answers is a stream lost while its connection lives: the connection is answered, pinged and open throughout.
const bound = 400;
const open: (Fake | Client)[] = [];

afterEach(async () => {
  answerWithinUpTo(undefined);
  for (const one of open.splice(0).reverse()) await one.close();
  dialWith(undefined);
});

async function client(handlers: Handlers): Promise<Client> {
  answerWithinUpTo(bound);
  const server = await fake(handlers);
  open.push(server);
  const connected = await connect({ endpoint: "api.virtax.example" });
  open.push(connected);
  return connected;
}

const never = () => new Promise(() => {});
const later = <T>(ms: number, value: T) => new Promise<T>((resolve) => setTimeout(() => resolve(value), ms));
const lost = { class: "unavailable", code: "connection-lost", message: `a control node did not answer within ${bound / 1000} s, and the call was given up` };

/** How a call ends: its failure, or "answered", or "waiting" when it has not ended by `ms`. */
async function ending(call: Promise<unknown>, ms = 5_000): Promise<unknown> {
  return Promise.race([
    call.then(
      () => "answered",
      (error: unknown) => (error instanceof VirtaxError ? error.failure : error),
    ),
    later(ms, "waiting"),
  ]);
}

test("a call whose answer is due at once and never comes fails as its connection lost, within the bound", async () => {
  const connected = await client({ "Network.List": never });
  const started = Date.now();
  expect(await ending(connected.network.list())).toEqual(lost);
  expect(Date.now() - started).toBeLessThan(bound + 2_000);
});

test("the bound is the client's own: no deadline is sent to the node", async () => {
  let deadline: unknown;
  const connected = await client({
    "Network.List": (call: { getDeadline(): unknown }) => {
      deadline = call.getDeadline();
      return { networks: [] };
    },
  });
  await connected.network.list();
  expect(deadline).toBe(Infinity);
});

test("after a call given up unanswered, the next call goes to another node", async () => {
  const nodes = (name: string) => ({ "Cluster.Nodes": () => ({ controls: [{ name, at: "127.0.0.1" }], members: [] }) });
  const one = await fake({ ...nodes("one"), "Network.List": never }, { address: "127.0.0.21", dial: false });
  open.push(one);
  const two = await fake({ ...nodes("two"), "Network.List": () => ({ networks: [{ id: "net_n2", name: "two" }] }) }, { address: "127.0.0.22", port: one.port, dial: false });
  open.push(two);
  dialWith({ resolve: async () => ["127.0.0.21", "127.0.0.22"], port: one.port });
  answerWithinUpTo(bound);
  const connected = await connect({ endpoint: "api.virtax.example" });
  open.push(connected);
  expect(await ending(connected.network.list())).toEqual(lost);
  expect((await connected.network.list()).map((network) => network.name)).toEqual(["two"]);
});

test("a call due at once that answers within the bound is answered", async () => {
  const connected = await client({ "Network.List": () => later(bound / 4, { networks: [{ id: "net_n1", name: "office" }] }) });
  expect((await connected.network.list()).map((network) => network.name)).toEqual(["office"]);
});

test("a call that waits by design has no bound of its own", async () => {
  const connected = await client({ "Disk.Ready": () => later(bound * 3, { id: "dsk_d1", name: "data", size: 1 << 30, ready: true }) });
  expect(await ending(connected.waitForReady({ id: "dsk_d1" } as never))).toBe("answered");
});

test("the calls that wait by design are the ones that answer once something is done", () => {
  expect([...waitsByDesign].sort()).toEqual(["Access.Paired", "Certificate.Ready", "Disk.Ready", "Host.Ready", "Point.Ready"]);
});

test("an upload whose answer never comes fails as its connection lost, within the bound from its last piece", async () => {
  let last = 0;
  const connected = await client({
    "Fs.Write": (call: grpc.ServerReadableStream<unknown, unknown>) => {
      call.on("data", () => {
        last = Date.now();
      });
      return never();
    },
  });
  expect(await ending(connected.machine.fs.write("mch_m1", "/f", "x"))).toEqual(lost);
  expect(Date.now() - last).toBeLessThan(bound + 2_000);
});

test("an upload's bound runs from its last piece, so a slow upload longer than the bound is answered", async () => {
  const connected = await client({
    "Fs.Write": (call: grpc.ServerReadableStream<unknown, unknown>) =>
      new Promise((resolve) => {
        call.on("data", () => {});
        call.on("end", () => resolve({ path: "/f", kind: "KIND_FILE", size: 6 }));
      }),
  });
  async function* slowly() {
    for (let n = 0; n < 6; n += 1) {
      await later(bound / 2, undefined);
      yield new Uint8Array([n]);
    }
  }
  expect(await ending(connected.machine.fs.write("mch_m1", "/f", slowly()))).toBe("answered");
});

test("an upload does not count the time its caller takes to hand on a piece, before the first or between them", async () => {
  const connected = await client({
    "Fs.Write": (call: grpc.ServerReadableStream<unknown, unknown>) =>
      new Promise((resolve) => {
        call.on("data", () => {});
        call.on("end", () => resolve({ path: "/f", kind: "KIND_FILE", size: 2 }));
      }),
  });
  async function* slowly() {
    await later(bound * 2, undefined);
    yield new Uint8Array([0]);
    await later(bound * 2, undefined);
    yield new Uint8Array([1]);
  }
  expect(await ending(connected.machine.fs.write("mch_m1", "/f", slowly()))).toBe("answered");
});

test("a read that goes silent after a piece fails as its connection lost", async () => {
  const connected = await client({
    "Fs.Read": (call: grpc.ServerWritableStream<unknown, unknown>) => {
      call.write({ bytes: Buffer.from("he") });
      return never();
    },
  });
  expect(await ending(connected.machine.fs.read("mch_m1", "/f"))).toEqual(lost);
});

test("a read's bound runs from its last piece, so a slow read longer than the bound is whole", async () => {
  const connected = await client({
    "Fs.Read": async (call: grpc.ServerWritableStream<unknown, unknown>) => {
      for (const piece of ["he", "ll", "o\n"]) {
        await later(bound / 2, undefined);
        call.write({ bytes: Buffer.from(piece) });
      }
      call.write({ end: { sent: 6 } });
    },
  });
  expect(new TextDecoder().decode(await connected.machine.fs.read("mch_m1", "/f"))).toBe("hello\n");
});

test("a read of a machine's logs is bounded, and a follow of them is not", async () => {
  const connected = await client({ "Inside.Logs": never });
  const drained = async (follow: boolean) => {
    for await (const _ of connected.machine.logs("mch_m1", { follow })) void _;
  };
  expect(await ending(drained(false))).toEqual(lost);
  expect(await ending(drained(true), bound * 3)).toBe("waiting");
});

test("a command whose call never answers its headers fails as its connection lost", async () => {
  const connected = await client({ "Inside.Exec": never });
  expect(await ending(connected.machine.spawn("mch_m1", ["true"]))).toEqual(lost);
});

test("a guest service's own operation has no bound at all: one that answers, headers and all, after the bound is answered", async () => {
  const connected = await client({
    "Inside.Call": (call: grpc.ServerDuplexStream<any, any>) =>
      new Promise<void>((resolve) => {
        call.on("data", () => {});
        call.on("end", () =>
          setTimeout(() => {
            call.write({ bytes: Buffer.from("done") });
            call.end();
            resolve();
          }, bound * 3),
        );
      }),
  });
  const answer = connected.machine.service("mch_m1", "backup").unary("/backup.Backup/Run", new Uint8Array([1]));
  expect(await ending(answer)).toBe("answered");
  expect(new TextDecoder().decode(await answer)).toBe("done");
});

test("a command that has started has no bound of its own, however long it says nothing", async () => {
  const connected = await client({
    "Inside.Exec": (call: grpc.ServerDuplexStream<unknown, unknown>) => {
      call.sendMetadata(new grpc.Metadata());
      return never();
    },
  });
  const process = await connected.machine.spawn("mch_m1", ["sleep", "60"]);
  expect(await ending(process.exit, bound * 3)).toBe("waiting");
});

test("a bun before 1.3.7 is told of once, and one from 1.3.7 is not", () => {
  expect(bunSays("1.3.6")).toBe("virtax: bun 1.3.6 loses one call in a hundred on a connection that is kept; bun 1.3.7 or later mends it");
  expect(bunSays("1.2.23")).toBeDefined();
  expect(bunSays("0.9.0")).toBeDefined();
  for (const mended of ["1.3.7", "1.3.10", "1.4.4", "2.0.0"]) expect(bunSays(mended)).toBeUndefined();
  expect(bunSays(undefined)).toBeUndefined();
});
