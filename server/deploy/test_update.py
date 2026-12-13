import runpy
import tempfile
import unittest
from pathlib import Path
from unittest.mock import Mock, patch


update = runpy.run_path(str(Path(__file__).with_name("physical-update")))


class UpdateTests(unittest.TestCase):
    def test_release_order_and_annotated_tags(self):
        refs = """older refs/tags/v0.9.9
tag refs/tags/v0.10.0
commit refs/tags/v0.10.0^{}
preview refs/tags/v1.0.0-rc1"""
        latest = update["latest"]
        with patch.dict(latest.__globals__, output=Mock(return_value=refs)):
            self.assertEqual(latest("release"), ("v0.10.0", "commit"))
        with patch.dict(latest.__globals__, output=Mock(return_value="")):
            self.assertEqual(latest("release"), ("v0.0.1", update["FIRST"]))

    def test_when_the_service_can_restart(self):
        can_restart = update["can_restart"]

        def check(state="idle", remaining_s=None, active=None, queued=False, on_printer=False,
                  scheduled=False, processes="1", extra=("start_print",)):
            device = {"info": {"id": "cc2"}, "status": {"state": state, "remaining_s": remaining_s}}
            request = {"id": "preq", "device_id": "cc2", "state": active}
            responses = [{"devices": [device]}, {
                "active": [request] if active else [],
                "queue": [request] if queued else [],
                "on_printer": ["preq"] if on_printer else [],
                "scheduled": [{}] if scheduled else [],
            }]
            with patch.dict(can_restart.__globals__, api=Mock(side_effect=responses),
                            config=Mock(return_value={"permissions": {"extra": list(extra)}}),
                            output=Mock(side_effect=["/group", "1"])), \
                    patch.object(Path, "read_text", return_value=processes):
                return can_restart()

        for case in [
            {},
            {"state": "offline"},
            {"state": "printing", "remaining_s": 300},
            {"state": "printing", "remaining_s": 960, "active": "running"},
            {"state": "printing", "remaining_s": 960, "queued": True},
            {"queued": True, "on_printer": True},
            {"state": "offline", "queued": True},
            {"queued": True, "extra": ()},
        ]:
            with self.subTest(case):
                self.assertTrue(check(**case))
        for case in [
            {"state": "printing", "remaining_s": 299, "active": "running"},
            {"state": "printing", "active": "running"},
            {"state": "preparing", "remaining_s": 960},
            {"state": "paused", "remaining_s": 960, "active": "running"},
            {"state": "busy"},
            {"state": "error"},
            {"state": "printing", "remaining_s": 960, "active": "armed"},
            {"active": "running"},
            {"state": "offline", "active": "running"},
            {"queued": True},
            {"state": "finished", "queued": True},
            {"scheduled": True},
            {"state": "printing", "remaining_s": 960, "processes": "1\n2"},
        ]:
            with self.subTest(case):
                self.assertFalse(check(**case))

    def test_busy_after_build_and_failed_restart(self):
        activate = update["activate"]
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            tmp = root / "backup"
            tmp.mkdir()
            binary = root / "server"
            binary.write_text("old")
            source = root / "build"
            source.write_text("new")
            stop = Mock()
            restart = Mock(side_effect=[RuntimeError("unhealthy"), None])
            with patch.dict(activate.__globals__, can_restart=Mock(side_effect=[False, True]),
                            systemctl=stop, restart=restart):
                self.assertFalse(activate({binary: source}, tmp, root, tmp))
                stop.assert_not_called()
                with self.assertRaisesRegex(RuntimeError, "unhealthy"):
                    activate({binary: source}, tmp, root, tmp)
                self.assertEqual(binary.read_text(), "old")
                self.assertEqual(restart.call_count, 2)
