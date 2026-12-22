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
        worker.sendall(command)
        end = time.monotonic() + 120
        while True:
            left = end - time.monotonic()
            if left <= 0:
                raise TimeoutError
            ready, _, _ = select.select([client, worker], [], [], left)
            if worker in ready:
                client.sendall(reply(worker))
                return
            if client in ready:
                data = client.recv(65536)
                if not data:
                    raise ConnectionAbortedError
                worker.sendall(data)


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
        for _ in range(900):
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
            if checked() != initial:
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
