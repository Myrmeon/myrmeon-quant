"""Real loopback TCP witnesses of relay byte transparency (fake venue, not Core)."""
import asyncio
import hashlib
import json
from pathlib import Path
import struct
import sys
import tempfile
import unittest

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from paper_delivery_probe import DeliveryRelay


def encode(doc):
    # Intentionally noncanonical JSON: reserializing would alter these bytes.
    body = json.dumps(doc, indent=2, sort_keys=False).encode()
    return struct.pack(">I", len(body)) + body


async def frame(reader):
    head = await reader.readexactly(4)
    return head + await reader.readexactly(struct.unpack(">I", head)[0])


def report(kind, sequence, client="target"):
    fill = kind == "FILLED"
    return encode({"type": "VENUE_REPORTS", "report_sequence": sequence, "reports": [{
        "client_order_id": client, "venue_order_id": "venue-id" if fill else "",
        "native_trade_id": "venue-trade" if fill else None, "kind": kind,
        "qty": "0.1" if fill else "0", "price": "100", "fee": "0", "fee_asset": "USDT",
        "provenance": "venue:controlled-unknown-canary" if not fill else "test-fake-venue",
    }]})


class RelayTests(unittest.IsolatedAsyncioTestCase):
    async def asyncSetUp(self):
        self.sessions = asyncio.Queue()
        self.writers = []
        async def venue_connected(reader, writer):
            self.writers.append(writer)
            await self.sessions.put((reader, writer))
        self.venue = await asyncio.start_server(venue_connected, "127.0.0.1", 0)
        host, port = self.venue.sockets[0].getsockname()[:2]
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.target_file = Path(temporary.name)/"unknown-target.json"
        self.relay = DeliveryRelay({"bind": f"{host}:{port}", "account": "fixture", "controlled_unknown_target_file": str(self.target_file)})
        self.host, self.port = (await self.relay.start()).rsplit(":", 1)
        self.port = int(self.port)

    async def asyncTearDown(self):
        await self.relay.close()
        self.venue.close()
        for writer in self.writers:
            writer.close()
        await asyncio.gather(*(w.wait_closed() for w in self.writers), return_exceptions=True)
        await self.venue.wait_closed()
        for _ in range(50):
            if not self.relay.connections:
                break
            await asyncio.sleep(.01)
        self.assertFalse(self.relay.connections)

    async def connect(self):
        reader, writer = await asyncio.open_connection(self.host, self.port)
        self.writers.append(writer)
        vr, vw = await asyncio.wait_for(self.sessions.get(), 2)
        return reader, writer, vr, vw

    async def arm_order(self, writer, venue_reader):
        self.relay.armed = True
        order = encode({"type": "VENUE_ORDER", "client_order_id": "target", "logical_order_id": "logical"})
        writer.write(order)
        await writer.drain()
        self.assertEqual(await asyncio.wait_for(frame(venue_reader), 2), order)
        # When the peer gets the native order, the exact target is already published.
        self.assertEqual(json.loads(self.target_file.read_bytes()), {
            "schema": "myrmeon-controlled-unknown-target/1", "account": "fixture",
            "client_order_id": "target", "logical_order_id": "logical"})
        await asyncio.wait_for(self.relay.observed.wait(), 2)
        self.assertEqual(self.relay.evidence["target_binding_sha256"], hashlib.sha256(self.target_file.read_bytes()).hexdigest())

    async def assert_held(self, reader):
        with self.assertRaises(asyncio.TimeoutError):
            await asyncio.wait_for(frame(reader), .05)

    async def test_authoritative_unknown_then_identical_fill(self):
        reader, writer, vr, vw = await self.connect()
        await self.arm_order(writer, vr)
        await self.assert_held(reader)  # relay must not invent UNKNOWN on forwarding order
        unknown, actual = report("UNKNOWN", 17), report("FILLED", 18)
        vw.write(unknown + actual)
        await vw.drain()
        self.assertEqual(await asyncio.wait_for(frame(reader), 2), unknown)
        await asyncio.wait_for(self.relay.venue_confirmed.wait(), 2)
        await self.assert_held(reader)
        # ACK is not synthesized/edited by relay; send one from the client.
        ack = encode({"type": "VENUE_MARKET", "report_ack": 17})
        writer.write(ack)
        await writer.drain()
        self.assertEqual(await asyncio.wait_for(frame(vr), 2), ack)
        self.relay.release.set()
        self.assertEqual(await asyncio.wait_for(frame(reader), 2), actual)
        e = self.relay.evidence
        self.assertEqual((e["unknown_sequence"], e["report_sequence"]), (17, 18))
        self.assertEqual(e["unknown_sha256"], hashlib.sha256(unknown[4:]).hexdigest())
        self.assertEqual(e["returned_sha256"], hashlib.sha256(actual[4:]).hexdigest())
        self.assertEqual(e["native_order_frames_forwarded"], 1)
        times = [e[k] for k in ("received_ns", "forwarded_ns", "unknown_sent_ns", "native_response_seen_ns", "native_response_released_ns")]
        self.assertEqual(times, sorted(times))

    async def test_reconnect_while_held_preserves_same_frame(self):
        reader, writer, vr, vw = await self.connect()
        await self.arm_order(writer, vr)
        unknown, actual = report("UNKNOWN", 41), report("FILLED", 42)
        vw.write(unknown + actual)
        await vw.drain()
        self.assertEqual(await asyncio.wait_for(frame(reader), 2), unknown)
        await asyncio.wait_for(self.relay.venue_confirmed.wait(), 2)
        await self.assert_held(reader)
        first_seen = self.relay.evidence["native_response_seen_ns"]
        writer.close()
        await writer.wait_closed()
        self.assertEqual(await asyncio.wait_for(vr.read(), 2), b"")
        reader2, writer2, vr2, vw2 = await self.connect()
        resume = encode({"type":"HELLO","logical_session":"report-stream/fixture/41"})
        writer2.write(resume)
        await writer2.drain()
        self.assertEqual(await asyncio.wait_for(frame(vr2), 2), resume)
        # A fake venue sends retained bytes. This is NOT a test of native resume.
        vw2.write(actual)
        await vw2.drain()
        await self.assert_held(reader2)
        self.relay.release.set()
        self.assertEqual(await asyncio.wait_for(frame(reader2), 2), actual)
        self.assertEqual(self.relay.evidence["native_response_seen_ns"], first_seen)
        self.assertEqual(self.relay.evidence["native_order_frames_forwarded"], 1)

    async def test_unarmed_report_not_held_or_rewritten(self):
        reader, writer, vr, vw = await self.connect()
        original = report("FILLED", 3, client="other")
        vw.write(original)
        await vw.drain()
        self.assertEqual(await asyncio.wait_for(frame(reader), 2), original)
        self.assertFalse(self.relay.venue_confirmed.is_set())
        self.assertEqual(self.relay.evidence, {})

    async def test_two_prearm_fills_do_not_bind_or_consume_target(self):
        reader, writer, vr, vw = await self.connect()
        for i in (1, 2):
            client = f"earlier-{i}"
            order = encode({"type": "VENUE_ORDER", "client_order_id": client, "logical_order_id": client})
            writer.write(order)
            await writer.drain()
            self.assertEqual(await asyncio.wait_for(frame(vr), 2), order)
            original = report("FILLED", i, client=client)
            vw.write(original)
            await vw.drain()
            self.assertEqual(await asyncio.wait_for(frame(reader), 2), original)
            self.assertFalse(self.target_file.exists())
        await self.arm_order(writer, vr)
        binding = self.target_file.read_bytes()
        vw.write(report("UNKNOWN", 3) + report("FILLED", 4))
        await vw.drain()
        self.assertEqual(await asyncio.wait_for(frame(reader), 2), report("UNKNOWN", 3))
        await asyncio.wait_for(self.relay.venue_confirmed.wait(), 2)
        await self.assert_held(reader)
        self.relay.release.set()
        self.assertEqual(await asyncio.wait_for(frame(reader), 2), report("FILLED", 4))
        self.assertEqual(self.target_file.read_bytes(), binding)

    async def test_existing_target_binding_refuses_rearm_before_forwarding(self):
        reader, writer, vr, vw = await self.connect()
        self.target_file.write_text("prior-binding", encoding="utf-8")
        self.relay.armed = True
        writer.write(encode({"type": "VENUE_ORDER", "client_order_id": "target", "logical_order_id": "logical"}))
        await writer.drain()
        self.assertEqual(await asyncio.wait_for(vr.read(), 2), b"")
        self.assertEqual(self.target_file.read_text(encoding="utf-8"), "prior-binding")
        self.assertEqual(self.relay.errors, ["ValueError: controlled UNKNOWN target already bound"])
        self.assertFalse(self.relay.observed.is_set())

    async def test_wrong_order_canary_is_not_silently_forwarded(self):
        reader, writer, vr, vw = await self.connect()
        vw.write(report("UNKNOWN", 1, client="early"))
        await vw.drain()
        self.assertEqual(await asyncio.wait_for(reader.read(), 2), b"")
        self.assertEqual(self.relay.errors, ["ValueError: controlled venue UNKNOWN belongs to a non-target order"])
        self.assertFalse(self.target_file.exists())

    async def test_reject_invalid_sequence_without_inventing_report(self):
        reader, writer, vr, vw = await self.connect()
        await self.arm_order(writer, vr)
        original = report("UNKNOWN", 0)
        vw.write(original)
        await vw.drain()
        self.assertEqual(await asyncio.wait_for(reader.read(), 2), b"")
        self.assertNotIn("unknown_sequence", self.relay.evidence)
        self.assertEqual(self.relay.errors, ["ValueError: controlled venue did not supply a valid report sequence"])


if __name__ == "__main__":
    unittest.main()
