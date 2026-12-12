"""Exercise the embedded app in a mock MCP host; never use a real queue or printer.

Run with `uv run --with playwright python apps/test_viewer.py` and Chromium.
"""

import base64
import json
import shutil
import unittest
from datetime import datetime
from pathlib import Path

from playwright.sync_api import expect, sync_playwright

APP = Path(__file__).parent
HTML = (
    (APP / "viewer.html")
    .read_text()
    .replace("__GEIST_WOFF2__", base64.b64encode((APP / "fonts/geist-latin.woff2").read_bytes()).decode())
    .replace("__VIEWER_QUEUE_URL__", "https://mock.invalid/queue")
    .replace("__VIEWER_QUEUE_TOKEN__", "fixture")
)

HOST = """
<style>body{margin:0}iframe{border:0;width:100%;height:100%}</style>
<iframe sandbox="allow-scripts"></iframe>
<script>
const frame = document.querySelector('iframe');
const send = msg => frame.contentWindow.postMessage({jsonrpc:'2.0', ...msg}, '*');
const notify = (name, params) => send({method:'ui/notifications/' + name, params});
let pages = [], initialized = false;
window.addEventListener('message', ({data:msg}) => {
  const {id, method, params} = msg;
  if (method === 'ui/initialize') send({id, result:{hostContext:{theme:'light'}}});
  if (method === 'ui/notifications/initialized') initialized = true;
  if (method === 'ui/request-display-mode') send({id, result:params});
  if (method === 'tools/call') send({id, result:pages[params.arguments.page]});
});
</script>
"""


class Viewer(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.runtime = sync_playwright().start()
        cls.browser = cls.runtime.chromium.launch(
            executable_path=shutil.which("chromium"), args=["--enable-unsafe-swiftshader"]
        )

    @classmethod
    def tearDownClass(cls):
        cls.browser.close()
        cls.runtime.stop()

    def setUp(self):
        self.posts = []
        self.errors = []
        self.snapshot = {
            "printers": [{"device_id": "a", "name": "Studio", "state": "idle"}],
            "queue": [
                {"request_id": "1", "device_id": "a", "title": "Knob", "material": "PLA"},
                {"request_id": "2", "device_id": "a", "title": "Base", "material": "PETG"},
            ],
        }
        self.page = self.browser.new_page(viewport={"width": 760, "height": 900})
        self.addCleanup(self.page.close)
        self.page.on("pageerror", lambda exc: self.errors.append(str(exc)))
        self.page.route("https://mock.invalid/**", self.serve_queue)
        self.page.route("https://host.invalid/", lambda r: r.fulfill(content_type="text/html", body=HOST))
        self.page.goto("https://host.invalid/")
        self.page.evaluate("html => frame.srcdoc = html", HTML)
        self.page.wait_for_function("initialized")
        self.app = self.page.frames[1]

    def tearDown(self):
        self.assertEqual(self.errors, [])

    def serve_queue(self, route):
        if self.snapshot is None:
            route.abort()
            return
        if route.request.method == "POST":
            self.posts.append((route.request.url, json.loads(route.request.post_data)))
        route.fulfill(json=self.snapshot, headers={"Access-Control-Allow-Origin": "*"})

    def result(self, kind, pages=(), **content):
        self.page.evaluate(
            """([structuredContent, data]) => {
              pages = data.map(structuredContent => ({structuredContent}));
              notify('tool-result', { structuredContent });
            }""",
            [{"viewer": {"kind": kind, "data_tool": "preview_data"}, **content}, pages],
        )

    def test_review(self):
        layers = [
            {"index": i, "z": (i + 1) / 5, "paths": [{"t": "wall", "pts": [0, 0, 1, 0, 1, 1]}]}
            for i in range(3)
        ]
        self.result(
            "gcode",
            [
                {"layer_count": 3, "layers": layers[:1], "next_page": 1},
                {"layer_count": 3, "layers": layers[1:]},
            ],
            title="Example",
            request_id="req_1",
            checks=[{"name": "fits_bed", "ok": False, "detail": "Outside print area"}],
        )
        expect(self.app.get_by_text("Failed: Fits bed", exact=False)).to_be_visible()
        expect(self.app.locator("#layerLabel")).to_have_text("Layer 3 / 3", timeout=15000)
        self.app.get_by_role("slider").press("Home")
        expect(self.app.locator("#zLabel")).to_have_text("Z 0.20 mm")
        self.app.get_by_role("button", name="Next layer").click()
        expect(self.app.locator("#layerLabel")).to_have_text("Layer 2 / 3")
        self.app.get_by_role("button", name="Single layer").click()
        self.app.get_by_role("button", name="Travel").click()
        self.app.get_by_role("button", name="Fullscreen").click()
        expect(self.app.get_by_role("button", name="Exit fullscreen")).to_be_visible()
        self.result("model", [{"positions": [0, 0, 0, 3, 0, 0, 0, 3, 0]}], name="test")
        expect(self.app.locator("#controls")).to_be_hidden()
        expect(self.app.locator("#warnings")).to_be_hidden()
        self.app.get_by_role("button", name="Wireframe").click()
        self.app.get_by_role("button", name="Top").click()
        self.app.get_by_role("button", name="Fit to view").click()
        expect(self.app.get_by_role("button", name="Isometric view")).to_have_attribute(
            "aria-pressed", "true"
        )
        self.assertEqual(self.posts, [])

    def test_live_host_appearance_preserves_the_open_schedule(self):
        self.result("queue")
        expect(self.app.locator("#status")).to_have_text("Live")
        self.app.locator(".job .action").first.click()
        self.app.get_by_role("button", name="Later").click()
        time = self.app.get_by_label("Do not print before")
        time.fill("21:05")
        self.page.evaluate(
            """notify('host-context-changed', {theme: 'dark', styles: {variables: {
              '--font-sans': 'monospace', '--color-background-primary': '#101020'
            }}})"""
        )
        expect(self.app.get_by_role("heading", name="Print queue")).to_have_css("font-family", "monospace")
        expect(self.app.locator("body")).to_have_css("background-color", "rgb(16, 16, 32)")
        expect(time).to_have_value("21:05")
        self.assertEqual(self.posts, [])

    def test_scheduling_is_local_to_one_job_and_requires_confirmation(self):
        self.result("queue")
        expect(self.app.locator("#status")).to_have_text("Live")
        self.app.locator(".job .action").first.click()
        self.app.get_by_role("button", name="Later").click()
        expect(self.app.locator(".confirm .primary")).to_be_disabled()
        self.app.get_by_label("Do not print before").fill("11:55")
        self.app.get_by_label("Do not print before").press("Escape")
        self.app.locator(".job .action").last.click()
        expect(self.app.locator(".confirm")).to_contain_text("PETG")
        expect(self.app.locator(".confirm .primary")).to_have_text("Bed clear, print now")
        self.app.get_by_role("button", name="Later").click()
        self.app.get_by_label("Do not print before").fill("21:05")
        self.assertEqual(self.posts, [])
        self.app.locator(".confirm .primary").click()
        expect(self.app.locator("#status")).to_have_text("Start scheduled")
        self.assertEqual(len(self.posts), 1)
        url, payload = self.posts[0]
        self.assertTrue(url.endswith("/start"))
        self.assertEqual(payload["request_id"], "2")
        self.assertTrue(payload["bed_clear"] and payload["filament_loaded"])
        self.assertEqual(
            datetime.fromisoformat(payload["not_before"]).astimezone().strftime("%H:%M"), "21:05"
        )

    def test_polling_cannot_change_a_confirmation_into_a_different_print(self):
        self.result("queue")
        expect(self.app.locator("#status")).to_have_text("Live")
        self.app.locator(".job .action").first.click()
        self.snapshot["queue"].reverse()
        self.app.evaluate("document.dispatchEvent(new Event('visibilitychange'))")
        expect(self.app.locator(".confirm")).to_have_count(0)
        self.assertEqual(self.posts, [])
        self.app.locator(".job .action").first.click()
        self.app.get_by_text("Bed clear, print now").click()
        expect(self.app.locator("#status")).to_have_text("Print sent")
        self.assertEqual(
            self.posts,
            [
                (
                    "https://mock.invalid/queue/start",
                    {
                        "request_id": "2",
                        "token": "fixture",
                        "bed_clear": True,
                        "filament_loaded": True,
                    },
                )
            ],
        )

    def test_offline_card_and_busy_printer_never_offer_to_start(self):
        data, self.snapshot = self.snapshot, None
        self.result("queue", **data)
        expect(self.app.locator("#status")).to_have_text("Read only")
        expect(self.app.locator(".job button:enabled")).to_have_count(0)
        self.snapshot = data
        self.snapshot["printers"][0]["state"] = "printing"
        self.app.get_by_role("button", name="Retry").click()
        expect(self.app.locator("#status")).to_have_text("Live")
        expect(self.app.locator(".action")).to_have_count(0)
        self.assertEqual(self.posts, [])

    def test_reorder_and_unschedule_are_not_starts(self):
        self.snapshot["printers"].append({"device_id": "b", "name": "Workshop", "state": "idle"})
        self.snapshot["queue"].append(
            {
                "device_id": "b",
                "title": "Foot",
                "request_id": "3",
                "scheduled_for": "2026-12-12T10:00:00Z",
            }
        )
        self.result("queue")
        self.app.get_by_role("button", name="Move up: Base").press("Enter")
        expect(self.app.locator("#status")).to_have_text("Order saved")
        self.assertEqual(self.posts[0][1]["order"], ["2", "1", "3"])
        self.app.get_by_role("button", name="Unschedule Foot").click()
        expect(self.app.locator("#status")).to_have_text("Schedule removed")
        self.assertEqual([url.split("/")[-1] for url, _ in self.posts], ["reorder", "unschedule"])
        self.assertEqual(self.posts[1][1]["device_id"], "b")

    def test_narrow_cards_without_webgl(self):
        self.page.set_viewport_size({"width": 320, "height": 760})
        self.page.route("https://cdn.jsdelivr.net/**", lambda r: r.abort())
        self.page.evaluate("notify('host-context-changed', {theme: 'dark'})")
        spool = {
            "color": "Red",
            "material": "PETG",
            "remaining_g": 560.3,
            "diameter_mm": 1.75,
            "initial_g": 1000,
        }
        self.result("filament", spools=[spool])
        expect(self.app.locator(".amount")).to_contain_text("560.3 g")
        self.result(
            "printer",
            name="Studio",
            loaded_spool=spool,
            status={"state": "printing", "job_file": "a" * 120, "progress": 0.35},
        )
        expect(self.app.locator(".device-info")).to_contain_text("35%")
        self.assertEqual(self.app.evaluate("document.body.scrollWidth"), 320)
        self.result("model", name="Knob", summary={"volume": "42 cm3"})
        expect(self.app.locator("#error")).to_contain_text("3D preview unavailable")
        expect(self.app.locator("#summary")).to_contain_text("42")
        self.result("queue")
        expect(self.app.locator("#status")).to_have_text("Live")
        expect(self.app.locator("#error")).to_be_hidden()
        self.assertEqual(self.app.evaluate("document.body.scrollWidth"), 320)
        self.assertEqual(self.posts, [])


if __name__ == "__main__":
    unittest.main()
