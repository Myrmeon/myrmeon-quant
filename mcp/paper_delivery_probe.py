"""A controlled byte-transparent loopback delivery gate for the Paper probe.

SimVenue owns every report, sequence and independent trade-tape entry. This gate
observes the armed order, forwards its venue-authored UNKNOWN immediately and
holds the original native execution frame until release. It never authors a
report, ACK, or sequence and never reserializes forwarded frames.
"""
import asyncio
import hashlib
import json
from pathlib import Path
import struct
import tempfile
import time


class DeliveryRelay:
    def __init__(self, venue_config):
        self.config = venue_config
        self.armed = False
        self.observed = asyncio.Event()
        self.venue_confirmed = asyncio.Event()
        self.release = asyncio.Event()
        self.evidence = {}
        self.connections = set()
        self.closing = False
        self.errors = []

    def _bind_unknown_target(self, doc):
        # This is a local, fixture-only control file, not a venue wire message.
        # Publish once, atomically, BEFORE forwarding the selected native order.
        # No report or sequence is synthesized by the relay.
        path = Path(self.config["controlled_unknown_target_file"])
        if path.exists():
            raise ValueError("controlled UNKNOWN target already bound")
        binding = {"schema": "myrmeon-controlled-unknown-target/1",
                   "account": self.config["account"],
                   "client_order_id": doc["client_order_id"],
                   "logical_order_id": doc["logical_order_id"]}
        if any(not isinstance(binding[k], str) or not binding[k]
               for k in ("account", "client_order_id", "logical_order_id")):
            raise ValueError("invalid controlled UNKNOWN target identity")
        body = json.dumps(binding, sort_keys=True, ensure_ascii=False).encode("utf-8")
        temporary = None
        try:
            with tempfile.NamedTemporaryFile(dir=path.parent, prefix=".unknown-target-", delete=False) as output:
                temporary = Path(output.name)
                output.write(body)
            temporary.replace(path)
        finally:
            if temporary is not None:
                temporary.unlink(missing_ok=True)
        return hashlib.sha256(body).hexdigest()

    async def start(self):
        self.server = await asyncio.start_server(self._accept, "127.0.0.1", 0)
        return "127.0.0.1:" + str(self.server.sockets[0].getsockname()[1])

    async def close(self):
        self.closing = True
        self.release.set()
        self.server.close()
        # On newer asyncio, wait_closed can wait for active transports. Retire
        # them before waiting, not afterwards.
        writers = tuple(self.connections)
        for writer in writers:
            writer.close()
        await asyncio.gather(*(w.wait_closed() for w in writers), return_exceptions=True)
        await self.server.wait_closed()

    async def _accept(self, client, client_writer):
        host, port = self.config["bind"].rsplit(":", 1)
        self.connections.add(client_writer)
        try:
            venue, venue_writer = await asyncio.open_connection(host, int(port))
        except OSError:
            client_writer.close()
            self.connections.discard(client_writer)
            return
        peers = (venue_writer, client_writer)
        if self.closing:
            for writer in peers:
                writer.close()
            await asyncio.gather(*(w.wait_closed() for w in peers), return_exceptions=True)
            self.connections.discard(client_writer)
            return
        self.connections.update(peers)

        async def copy(reader, writer, outbound):
            while True:
                header = await reader.readexactly(4)
                length = struct.unpack(">I", header)[0]
                if not 0 < length <= 16 * 1024 * 1024:
                    raise ValueError("invalid controlled frame length")
                frame = await reader.readexactly(length)
                doc = json.loads(frame)
                if outbound and doc.get("type") == "VENUE_ORDER" and self.armed:
                    self.armed = False
                    received_ns = time.time_ns()
                    target_sha256 = self._bind_unknown_target(doc)
                    self.evidence = {
                        "client_order_id": doc["client_order_id"],
                        "logical_order_id": doc["logical_order_id"],
                        "order_sha256": hashlib.sha256(frame).hexdigest(),
                        "received_ns": received_ns,
                        "target_binding_sha256": target_sha256,
                        "target_bound_ns": time.time_ns(),
                        "native_order_frames_forwarded": 0,
                    }
                    writer.write(header + frame)
                    self.evidence["native_order_frames_forwarded"] += 1
                    self.evidence["forwarded_ns"] = time.time_ns()
                    await writer.drain()
                    self.observed.set()
                    continue
                if outbound and doc.get("type") == "VENUE_ORDER" and doc["client_order_id"] == self.evidence.get("client_order_id"):
                    self.evidence["native_order_frames_forwarded"] += 1
                if not outbound and doc.get("type") == "VENUE_REPORTS":
                    target = self.evidence.get("client_order_id")
                    reports = doc["reports"]
                    if any(r.get("kind") == "UNKNOWN"
                           and r.get("provenance") == "venue:controlled-unknown-canary"
                           and (not target or r.get("client_order_id") != target) for r in reports):
                        raise ValueError("controlled venue UNKNOWN belongs to a non-target order")
                    mine = [r for r in reports if target and r.get("client_order_id") == target]
                    if mine:
                        sequence = doc.get("report_sequence")
                        if type(sequence) is not int or sequence <= 0:
                            raise ValueError("controlled venue did not supply a valid report sequence")
                        digest = hashlib.sha256(frame).hexdigest()
                        fields = ("client_order_id", "venue_order_id", "native_trade_id", "kind", "qty", "price", "fee", "fee_asset")
                        if len(reports) == len(mine) == 1 and mine[0].get("kind") == "UNKNOWN":
                            if mine[0].get("provenance") != "venue:controlled-unknown-canary":
                                raise ValueError("UNKNOWN is not the configured venue canary")
                            if "unknown_sequence" in self.evidence:
                                if (sequence, digest) != (self.evidence["unknown_sequence"], self.evidence["unknown_sha256"]):
                                    raise ValueError("changed replay of held order UNKNOWN")
                            else:
                                self.evidence.update(unknown_sequence=sequence, unknown_sha256=digest,
                                    unknown_reports=[{k: r[k] for k in fields} for r in mine],
                                    unknown_sent_ns=time.time_ns())
                        elif any(r.get("native_trade_id") and r.get("kind") in ("PARTIALLY_FILLED", "FILLED") for r in mine):
                            if sequence != self.evidence.get("unknown_sequence", -2) + 1:
                                raise ValueError("execution frame does not follow the designated venue UNKNOWN")
                            if "report_sequence" in self.evidence:
                                if (sequence, digest) != (self.evidence["report_sequence"], self.evidence["returned_sha256"]):
                                    raise ValueError("changed replay of held execution frame")
                            else:
                                self.evidence.update(report_sequence=sequence, returned_sha256=digest,
                                    venue_reports=[{k: r[k] for k in fields} for r in reports],
                                    native_response_seen_ns=time.time_ns())
                            self.venue_confirmed.set()
                            await self.release.wait()
                            self.evidence.setdefault("native_response_released_ns", time.time_ns())
                        else:
                            raise ValueError("unexpected target report in controlled UNKNOWN/fill scenario")
                writer.write(header + frame)
                await writer.drain()

        work = [asyncio.create_task(copy(client, venue_writer, True)), asyncio.create_task(copy(venue, client_writer, False))]
        try:
            done, _ = await asyncio.wait(work, return_when=asyncio.FIRST_COMPLETED)
            for job in done:
                if not job.cancelled():
                    error = job.exception()
                    if error is not None and not isinstance(error, (asyncio.IncompleteReadError, ConnectionError)):
                        self.errors.append(f"{type(error).__name__}: {error}")
        finally:
            for job in work:
                job.cancel()
            await asyncio.gather(*work, return_exceptions=True)
            for writer in peers:
                writer.close()
            self.connections.difference_update(peers)
