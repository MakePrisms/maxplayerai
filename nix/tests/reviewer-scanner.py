"""Run with python3 -B nix/tests/reviewer-scanner.py. No network or AV required."""
import importlib.util
from pathlib import Path
import socket
import sys
import tempfile
import time
import unittest
from unittest.mock import patch

spec = importlib.util.spec_from_file_location(
    "av", Path(__file__).resolve().parents[1] / "reviewer-scanner.py")
av = importlib.util.module_from_spec(spec)
spec.loader.exec_module(av)


class Supervisor(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        av.DB = av.RUN = Path(tmp.name)
        av.RECORD = av.RUN / "loaded.json"
        now = int(time.time())
        self.record = dict(definitions=123, database_at=now - 100, checked_at=now)
        self.header = f"ClamAV-VDB:date:123:1:90:hash:sig:user:{now-100}".encode()
        (av.DB / "daily.cvd").write_bytes(self.header.ljust(512))
        av.atomic(av.DB / "checked.json", self.record)

    def test_expired_or_ambiguous(self):
        self.assertEqual(av.checked(), self.record)
        with patch.object(av.time, "time", return_value=self.record["checked_at"] + 86401):
            self.assertRaises(ValueError, av.checked)
        (av.DB / "daily.cld").write_bytes(self.header.ljust(512))
        self.assertRaises(ValueError, av.checked)

    def test_generation(self):
        for version in (122, 123):
            a, b = socket.socketpair()
            with b, patch.object(av, "connect", return_value=a):
                b.sendall(f"ClamAV 1.4.6/{version}/date\0".encode())
                b.shutdown(socket.SHUT_WR)
                if version == 122:
                    self.assertRaises(ValueError, av.loaded, self.record)
                    self.assertFalse(av.RECORD.exists())
                else:
                    av.loaded(self.record)
                    self.assertEqual(av.RECORD.stat().st_mode & 0o777, 0o640)

    def test_disconnect_reaps_worker(self):
        c, peer = socket.socketpair()
        w, engine = socket.socketpair()
        with c, peer, w, engine, patch.object(av, "connect", return_value=w):
            peer.sendall(b"zINSTREAM\0")
            peer.shutdown(socket.SHUT_WR)
            with self.assertRaises(ConnectionAbortedError):
                with av.child([sys.executable, "-c", "import time; time.sleep(60)"]) as child:
                    av.atomic(av.RECORD, self.record)
                    av.relay(c)
            self.assertIsNotNone(child.poll())
            self.assertFalse(av.RECORD.exists())

    def test_control_commands_not_forwarded(self):
        c, peer = socket.socketpair()
        with c, peer, patch.object(av, "connect") as connect:
            peer.sendall(b"zSHUTDOWN\0")
            av.relay(c)
            connect.assert_not_called()


if __name__ == "__main__":
    unittest.main()
