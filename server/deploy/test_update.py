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

    def test_busy_service(self):
        idle = update["idle"]
        for state, active, scheduled, processes in [
            ("printing", [], [], "1"),
            ("offline", [{}], [], "1"),
            ("idle", [], [{}], "1"),
            ("idle", [], [], "1\n2"),
        ]:
            responses = [{"devices": [{"status": {"state": state}}]},
                         {"active": active, "scheduled": scheduled}]
            with patch.dict(idle.__globals__, api=Mock(side_effect=responses),
                            output=Mock(side_effect=["/group", "1"])), \
                    patch.object(Path, "read_text", return_value=processes):
                self.assertFalse(idle())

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
            with patch.dict(activate.__globals__, idle=Mock(side_effect=[False, True]),
                            systemctl=stop, restart=restart):
                self.assertFalse(activate({binary: source}, tmp, root, tmp))
                stop.assert_not_called()
                with self.assertRaisesRegex(RuntimeError, "unhealthy"):
                    activate({binary: source}, tmp, root, tmp)
                self.assertEqual(binary.read_text(), "old")
                self.assertEqual(restart.call_count, 2)
