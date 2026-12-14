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
WORKBENCH = (
    (APP / "viewer.html")
    .read_text()
    .replace("__GEIST_WOFF2__", base64.b64encode((APP / "fonts/geist-latin.woff2").read_bytes()).decode())
    .replace("__VIEWER_QUEUE_URL__", "https://mock.invalid/queue")
)
HTML = WORKBENCH.replace("__VIEWER_QUEUE_TOKEN__", "fixture")
# The policy T3 Code puts at the top of a card.
CSP = (
    "default-src 'none'; script-src 'unsafe-inline' https://cdn.jsdelivr.net; style-src 'unsafe-inline' "
    "https://cdn.jsdelivr.net; img-src data: blob:; font-src data:; connect-src https://mock.invalid; "
    "frame-src blob:; object-src 'none'; base-uri 'none'; form-action 'none'"
)


def card(html, version="saved"):
    """A saved card: apps/card.html around a workbench, the way the server builds it."""
    page = (
        (APP / "card.html")
        .read_text()
        .replace("__CARD_SERVER__", "https://mock.invalid")
        .replace("__CARD_TOKEN__", "fixture")
        .replace("__CARD_VERSION__", version)
        .replace("__CARD_APP__", json.dumps(html).replace("<", "\\u003c"))
    )
    doctype = "<!doctype html>"
    assert page.startswith(doctype)
    return f'{doctype}<meta http-equiv="Content-Security-Policy" content="{CSP}">{page[len(doctype):]}'


HOST = """
<style>body{margin:0}iframe{border:0;width:100%;height:100%}</style>
<iframe sandbox="allow-scripts"></iframe>
<script>
const frame = document.querySelector('iframe');
const send = msg => frame.contentWindow.postMessage({jsonrpc:'2.0', ...msg}, '*');
const notify = (name, params) => send({method:'ui/notifications/' + name, params});
let pages = [], initialized = false, loads = 0, opened = 0;
frame.addEventListener('load', () => loads++);
window.addEventListener('message', ({data:msg}) => {
  const {id, method, params} = msg;
  if (method === 'ui/initialize') {
    opened++;
    send({id, result:{hostContext:{theme:'light'}}});
  }
  if (method === 'ui/notifications/initialized') initialized = true;
  if (method === 'ui/request-display-mode') send({id, result:params});
  if (method === 'tools/call') send({id, result:pages[params.arguments.page]});
});
</script>
"""


class Viewer(unittest.TestCase):
    """The workbench on its own, directly in the host's frame."""

    PAGE = HTML
    DEPTH = 1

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
        self.current = None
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
        self.open(self.PAGE)

    def open(self, html):
        self.page.evaluate("html => { initialized = false; loads = opened = 0; frame.srcdoc = html; }", html)
        self.page.wait_for_function("initialized")
        self.app = self.page.frames[self.DEPTH]

    def tearDown(self):
        self.assertEqual(self.errors, [])

    def serve_queue(self, route):
        if "/viewer/app" in route.request.url:
            self.serve_app(route)
            return
        if self.snapshot is None:
            route.abort()
            return
        if route.request.method == "POST":
            self.posts.append((route.request.url, json.loads(route.request.post_data)))
        route.fulfill(json=self.snapshot, headers={"Access-Control-Allow-Origin": "*"})

    def serve_app(self, route):
        """The server's current workbench: `self.current` is its (version, html), None when it is out of reach."""
        cors = {"Access-Control-Allow-Origin": "*"}
        if self.current is None:
            route.abort()
        elif route.request.url.endswith("?have=" + self.current[0]):
            route.fulfill(status=204, headers=cors)
        else:
            version, html = self.current
            route.fulfill(json={"app": "physical-viewer", "version": version, "html": html}, headers=cors)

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
              '--font-sans': 'monospace', '--color-text-primary': '#e0e0ff'
            }}})"""
        )
        expect(self.app.get_by_role("heading", name="Print queue")).to_have_css("font-family", "monospace")
        expect(self.app.locator("body")).to_have_css("color", "rgb(224, 224, 255)")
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

    def test_removing_a_queued_job_takes_a_second_press(self):
        self.snapshot["printers"][0]["state"] = "printing"
        self.result("queue")
        remove = self.app.get_by_role("button", name="Remove from queue: Base")
        remove.click()
        expect(self.app.locator(".confirm")).to_contain_text("Remove Base from the queue?")
        self.app.get_by_role("button", name="Keep").click()
        expect(remove).to_be_focused()
        remove.click()
        self.assertEqual(self.posts, [])
        self.snapshot["queue"].pop()
        self.app.get_by_role("button", name="Remove", exact=True).click()
        expect(self.app.locator("#status")).to_have_text("Removed from queue")
        self.assertEqual(
            self.posts, [("https://mock.invalid/queue/remove", {"request_id": "2", "token": "fixture"})]
        )
        expect(self.app.locator(".job")).to_have_count(1)
        # The last job can go too, with nothing left to reorder.
        expect(self.app.get_by_role("button", name="Remove from queue: Knob")).to_be_enabled()
        expect(self.app.get_by_role("button", name="Move up: Knob")).to_have_count(0)

    def test_a_queued_print_is_removed_on_its_own_card(self):
        job = self.snapshot["queue"][0]
        self.snapshot["request"] = {**job, "state": "approved"}
        self.result("model", [{"positions": [0, 0, 0, 3, 0, 0, 0, 3, 0]}], name="Knob", request_id="1")
        self.app.get_by_role("button", name="Remove from queue: Knob").click()
        self.snapshot["queue"].pop(0)
        self.snapshot["request"]["state"] = "cancelled"
        self.app.get_by_role("button", name="Remove", exact=True).click()
        expect(self.app.locator("#status")).to_have_text("Cancelled")
        self.assertEqual([url.split("/")[-1] for url, _ in self.posts], ["remove"])

    def theme(self, appearance, accent, **colors):
        """The host switches to a theme, the way T3 Code says it: its accent comes as the ring, "info" stays blue."""
        variables = {"--color-ring-primary": accent, "--color-background-info": "#3b82f6"}
        variables |= {"--color-" + name.replace("_", "-"): value for name, value in colors.items()}
        self.page.evaluate(
            """([theme, variables]) => {
              frame.style.colorScheme = theme;
              notify('host-context-changed', {theme, styles: {variables}});
            }""",
            [appearance, variables],
        )
        self.app.wait_for_function(
            "accent => getComputedStyle(document.documentElement).getPropertyValue('--accent-fill') === accent",
            arg=accent,
        )

    def test_any_host_theme_colours_the_card(self):
        self.result("queue")
        self.app.locator(".job .action").first.click()
        start = self.app.get_by_text("Bed clear, print now")
        for appearance, accent, rgb, text in [
            ("dark", "#e8d44d", "rgb(232, 212, 77)", "0 0 0"),
            ("light", "#0b5d4e", "rgb(11, 93, 78)", "1 1 1"),
            ("dark", "#b0b0b0", "rgb(176, 176, 176)", "0 0 0"),
        ]:
            self.theme(appearance, accent)
            expect(start).to_have_css("background-color", rgb)
            expect(start).to_have_css("color", f"color(srgb-linear {text})")
        # The thread's background, which may be a picture, shows through.
        expect(self.app.locator("body")).to_have_css("background-color", "rgba(0, 0, 0, 0)")

    def test_toolpaths_follow_the_theme_and_stay_distinct(self):
        layer = {"index": 0, "z": 1, "paths": [{"t": "wall", "pts": [0, 0, 9, 0, 9, 9, 0, 9, 0, 0]}]}
        self.result("gcode", [{"layer_count": 1, "layers": [layer]}])
        expect(self.app.locator("#layerLabel")).to_have_text("Layer 1 / 1", timeout=15000)
        swatches = """[...document.querySelectorAll('#legend button')].map(b => {
          b.setAttribute('aria-pressed', true);
          return getComputedStyle(b, ':before').backgroundColor;
        })"""
        for accent, rgb in [
            ("#8800ff", "rgb(136, 0, 255)"),
            ("#00b894", "rgb(0, 184, 148)"),
            ("#ff5a36", "rgb(255, 90, 54)"),
        ]:
            self.theme("dark", accent)
            colors = self.app.evaluate(swatches)
            self.assertEqual(colors[0], rgb)
            self.assertEqual(len(set(colors)), 5, colors)
        # A grey accent would look like "other".
        self.theme("dark", "#a3a3a3", text_secondary="#a3a3a3")
        self.assertEqual(len(set(self.app.evaluate(swatches))), 5)

    def test_the_open_model_is_recoloured(self):
        self.result("model", [{"positions": [0, 0, 0, 30, 0, 0, 0, 30, 0]}], name="Plate")
        expect(self.app.locator("#progress")).to_be_hidden(timeout=15000)
        self.app.get_by_role("button", name="Top").click()

        def middle():
            self.page.wait_for_timeout(400)
            shot = self.app.locator("#view").screenshot()
            return self.page.evaluate(
                """async png => {
                  const image = await createImageBitmap(await (await fetch('data:image/png;base64,' + png)).blob());
                  const c = new OffscreenCanvas(1, 1).getContext('2d');
                  c.drawImage(image, -Math.round(image.width / 2 - 20), -Math.round(image.height / 2 + 20));
                  return [...c.getImageData(0, 0, 1, 1).data];
                }""",
                base64.b64encode(shot).decode(),
            )

        self.theme("dark", "#ff2020")
        red = middle()
        self.assertGreater(red[0], 2 * red[2], red)
        self.theme("dark", "#2020ff")
        blue = middle()
        self.assertGreater(blue[2], 2 * blue[0], blue)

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


class Card(Viewer):
    """The same workbench inside a saved card (every test above again), and how the card updates itself."""

    PAGE = card(WORKBENCH)
    DEPTH = 2
    NEWER = WORKBENCH.replace("'Print queue'", "'Newer queue'")

    def tick(self):
        """What the card's timer does every 30 s."""
        with self.page.expect_event("requestfinished", lambda r: "/viewer/app" in r.url):
            self.page.frames[1].evaluate("document.dispatchEvent(new Event('visibilitychange'))")

    def heading(self):
        return self.page.frame_locator("iframe").frame_locator("iframe").locator("#title")

    def test_an_old_card_opens_with_the_servers_workbench(self):
        self.current = ("newer", self.NEWER)
        self.open(self.PAGE)
        self.result("queue")
        expect(self.heading()).to_have_text("Newer queue")
        # The server's answer has no token in it; the card filled in its own.
        self.app.locator(".job .action").first.click()
        self.app.get_by_text("Bed clear, print now").click()
        expect(self.app.locator("#status")).to_have_text("Print sent")
        self.assertEqual(self.posts[0][1]["token"], "fixture")

    def test_an_open_card_updates_in_place(self):
        self.result("queue")
        expect(self.heading()).to_have_text("Print queue")
        self.page.evaluate("notify('host-context-changed', {theme: 'dark'})")
        self.current = ("newer", self.NEWER)
        self.tick()
        # The host sent the result and the theme once; the card repeats them to the new workbench.
        expect(self.heading()).to_have_text("Newer queue")
        app = self.page.frames[-1]
        expect(app.locator("#status")).to_have_text("Live")
        expect(app.locator("html")).to_have_attribute("data-theme", "dark")
        app.wait_for_function("innerHeight > 150")
        # T3 Code closes a card whose document loads twice.
        self.assertEqual(self.page.evaluate("[loads, opened]"), [1, 1])
        app.evaluate("window.kept = true")
        self.tick()
        self.assertTrue(app.evaluate("window.kept"))

    def test_a_card_in_use_waits_with_its_update(self):
        self.result("queue")
        expect(self.app.locator("#status")).to_have_text("Live")
        self.app.locator(".job .action").first.click()
        self.current = ("newer", self.NEWER)
        self.page.frames[1].evaluate("document.dispatchEvent(new Event('visibilitychange'))")
        self.page.wait_for_timeout(300)
        expect(self.app.locator(".confirm")).to_be_visible()
        self.page.frames[1].evaluate("document.activeElement.blur()")
        self.tick()
        expect(self.heading()).to_have_text("Newer queue")
        self.assertEqual(self.posts, [])

    def test_a_strange_answer_changes_nothing(self):
        self.page.route(
            "https://mock.invalid/viewer/app**",
            lambda r: r.fulfill(json={"html": "<h1>Hi"}, headers={"Access-Control-Allow-Origin": "*"}),
        )
        self.open(self.PAGE)
        self.result("queue")
        expect(self.heading()).to_have_text("Print queue")


if __name__ == "__main__":
    unittest.main()
