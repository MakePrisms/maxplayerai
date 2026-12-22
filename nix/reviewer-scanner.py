"""One local clamd slot. Only freshclam's account can write the databases."""
import contextlib
import json
import os
from pathlib import Path
import re
import select
import socket
import subprocess
import sys
import time

DB = Path("/var/lib/mp-av-update")
RUN = Path("/run/mp-av")
PRIVATE = RUN / "private"
RECORD = RUN / "loaded.json"


def definitions():
    # Read the signed database build time, never local file mtime. A successful
    # freshclam check must match what this process actually loaded.
    daily, = [p for p in (DB / "daily.cvd", DB / "daily.cld") if p.exists()]
    with daily.open("rb") as f:
        fields = f.read(512).rstrip(b" \0").split(b":")
    if fields[0] != b"ClamAV-VDB" or len(fields) != 9:
        raise ValueError("invalid database header")
    return int(fields[2]), int(fields[8])


def atomic(path, data):
    tmp = path.with_suffix(".tmp")
    tmp.write_text(json.dumps(data))
    tmp.chmod(0o640)
    tmp.replace(path)


def checked():
    record = json.loads((DB / "checked.json").read_text())
    now = int(time.time())
    if not (0 < record["database_at"] <= record["checked_at"] <= now
            and now - record["checked_at"] <= 86400
            and now - record["database_at"] <= 172800
            and definitions() == (record["definitions"], record["database_at"])):
        raise ValueError("unverified database")
    return record


def connect():
    sock = socket.socket(socket.AF_UNIX)
    sock.settimeout(5)
    try:
        sock.connect(str(PRIVATE / "clamd.sock"))
        return sock
    except BaseException:
        sock.close()
        raise


def reply(sock):
    buf = bytearray()
    while len(buf) <= 1024:
        part = sock.recv(1025 - len(buf))
        if not part:
            if buf.endswith(b"\0") and buf.count(0) == 1:
                return bytes(buf)
            break
        buf.extend(part)
    raise ValueError("invalid reply")


def loaded(record):
    with connect() as sock:
        sock.sendall(b"zVERSION\0")
        version = reply(sock)
    m = re.fullmatch(rb"ClamAV ([0-9a-zA-Z._-]+)/([0-9]+)/[ -~]+\x00", version)
    if not m or int(m[2]) != record["definitions"] or checked() != record:
        raise ValueError("loaded database mismatch")
    atomic(RECORD, dict(record, engine=m[1].decode()))


def refresh(previous):
    current = checked()
    if previous == current:
        return previous
    if any(current[k] != previous[k] for k in ("definitions", "database_at")):
        return None
    # Refresh freshness only after verifying the running daemon. Do not
    # publish a new generation until a replacement process has loaded it.
    loaded(current)
    return current


def relay(client):
    # Do not let clients issue clamd control commands. Watch both sockets,
    # including during upload. Losing the reviewer must reap the engine before
    # we can accept the next scan, even if clamd is stuck parsing a sample.
    client.settimeout(5)
    command = bytearray()
    while not command.endswith(b"\0") and len(command) < 11:
        byte = client.recv(1)
        if not byte:
            return
        command.extend(byte)
    if command not in (b"zVERSION\0", b"zINSTREAM\0"):
        return
    with connect() as worker:
        # Bound buffering to one chunk and keep reading early refusals even
        # when clamd is not ready for another write.
        worker.setblocking(False)
        pending = memoryview(command)
        end = time.monotonic() + 120
        while True:
            left = end - time.monotonic()
            if left <= 0:
                raise TimeoutError
            ready, writable, _ = select.select(
                [worker] if pending else [client, worker],
                [worker] if pending else [], [], left)
            if worker in ready:
                worker.settimeout(min(5, max(0.001, end - time.monotonic())))
                client.sendall(reply(worker))
                return
            if worker in writable:
                try:
                    sent = worker.send(pending)
                except BlockingIOError:
                    continue
                if not sent:
                    raise ConnectionAbortedError
                pending = pending[sent:]
            if client in ready:
                pending = memoryview(client.recv(65536))
                if not pending:
                    raise ConnectionAbortedError


@contextlib.contextmanager
def child(args):
    proc = subprocess.Popen(args)
    try:
        yield proc
    finally:
        RECORD.unlink(missing_ok=True)
        proc.kill()
        proc.wait()


def run(args):
    PRIVATE.mkdir(mode=0o700, exist_ok=True)
    public = RUN / "scanner.sock"
    public.unlink(missing_ok=True)
    RECORD.unlink(missing_ok=True)
    initial = checked()
    with child(args) as proc, socket.socket(socket.AF_UNIX) as listener:
        # Cold definition loads can exceed 90s on an emulated or slow host.
        # No public socket or ready record until clamd reports the right DB.
        # This does not extend the 120s review scan deadline.
        for _ in range(6000):
            if proc.poll() is not None:
                raise RuntimeError("scanner stopped")
            try:
                loaded(initial)
                break
            except (FileNotFoundError, ConnectionRefusedError):
                time.sleep(0.1)
        else:
            raise TimeoutError
        listener.bind(str(public))
        public.chmod(0o660)
        listener.listen(1)
        while proc.poll() is None:
            initial = refresh(initial)
            if initial is None:
                return  # systemd starts a new generation
            if select.select([listener], [], [], 2)[0]:
                with listener.accept()[0] as client:
                    relay(client)


if __name__ == "__main__":
    if sys.argv[1:] == ["stamp"]:
        version, built = definitions()
        atomic(DB / "checked.json", dict(definitions=version, database_at=built,
                                         checked_at=int(time.time())))
    else:
        run(sys.argv[1:])
