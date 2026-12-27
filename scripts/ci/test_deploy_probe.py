"""Adversarial tests for the deployment HTTP probe (stdlib only)."""

import contextlib
import io
import threading
import unittest
import urllib.parse
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from unittest.mock import patch

import deploy_probe as probe


class Clock:
    def __init__(self):
        self.now = 0

    def time(self):
        return self.now

    def sleep(self, seconds):
        self.now += seconds


class ProbeTests(unittest.TestCase):
    def setUp(self):
        self.output = io.StringIO()
        self.enterContext(contextlib.redirect_stdout(self.output))
        self.enterContext(contextlib.redirect_stderr(self.output))
        self.clock = Clock()
        self.enterContext(patch.object(probe.time, "time", self.clock.time))
        self.enterContext(patch.object(probe.time, "sleep", self.clock.sleep))

    def test_refused_boot_exits_one_and_reports_connection_error(self):
        with patch.object(probe, "get", side_effect=ConnectionRefusedError("refused")):
            with self.assertRaises(SystemExit) as error:
                probe.wait("http://localhost:1")
        self.assertEqual(error.exception.code, 1)
        self.assertIn("never answered 200", self.output.getvalue())
        self.assertIn("refused", self.output.getvalue())

    def test_non_200_health_cannot_pass(self):
        with patch.object(probe, "get", return_value=(503, "unready")):
            with self.assertRaises(SystemExit) as error:
                probe.wait("http://localhost:1")
        self.assertEqual(error.exception.code, 1)
        self.assertIn("last: 503", self.output.getvalue())

    def test_health_can_recover_after_refusal_and_unready_response(self):
        with patch.object(probe, "get", side_effect=[ConnectionRefusedError(), (503, ""), (200, "ok")]):
            probe.wait("http://localhost:1")
        self.assertIn("is up", self.output.getvalue())

    def test_missing_csrf_stops_before_post(self):
        with patch.object(probe, "get", return_value=(200, '<form></form>')):
            with patch.object(probe, "Client") as client:
                with self.assertRaises(SystemExit) as error:
                    probe.form("http://localhost:1", "Ada")
        self.assertEqual(error.exception.code, 1)
        client.return_value.open.assert_not_called()
        self.assertIn("no _csrf", self.output.getvalue())

    def test_rejected_action_exits_one_with_its_answer(self):
        form = '<input type="hidden" name="_csrf" value="token">'
        with patch.object(probe, "get", return_value=(200, form)):
            with patch.object(probe, "Client") as client:
                client.return_value.open.return_value = (403, "wrong origin")
                with self.assertRaises(SystemExit) as error:
                    probe.form("http://localhost:1", "Ada")
        self.assertEqual(error.exception.code, 1)
        self.assertIn("403: wrong origin", self.output.getvalue())

    def test_a_page_that_forgot_the_name_turns_the_probe_red(self):
        form = '<input type="hidden" name="_csrf" value="token">'
        for after in ((200, "Hello, whoever you are"), (500, "Hello, Ada")):
            with patch.object(probe, "get", side_effect=[(200, form), after]):
                with patch.object(probe, "Client") as client:
                    client.return_value.open.return_value = (303, "")
                    with self.assertRaises(SystemExit) as error:
                        probe.form("http://localhost:1", "Ada")
            self.assertEqual(error.exception.code, 1)
            self.assertIn("does not greet Ada", self.output.getvalue())

    def test_the_form_keeps_secure_cookie_origin_csrf_and_encoded_name(self):
        state = {"greeting": "", "posts": 0, "redirects": 0}

        class Handler(BaseHTTPRequestHandler):
            def log_message(self, *args):
                pass

            def do_GET(self):
                if self.path == "/unexpected-redirect":
                    state["redirects"] += 1
                self.send_response(200)
                self.send_header("Set-Cookie", "__Host-tab=tab-value; Secure; HttpOnly; Path=/")
                self.end_headers()
                self.wfile.write(('<input type="hidden" name="_csrf" value="csrf-value">'
                                  + state["greeting"]).encode())

            def do_POST(self):
                state["posts"] += 1
                state["path"] = self.path
                state["origin"] = self.headers.get("Origin")
                state["cookie"] = self.headers.get("Cookie")
                size = int(self.headers["Content-Length"])
                state["fields"] = urllib.parse.parse_qs(self.rfile.read(size).decode())
                state["greeting"] = "Hello, " + state["fields"]["name"][0]
                self.send_response(303)
                self.send_header("Location", "/unexpected-redirect")
                self.end_headers()

        server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        thread = threading.Thread(target=server.serve_forever, daemon=True)
        thread.start()
        try:
            base = f"http://127.0.0.1:{server.server_port}"
            name = "Ada + unicode-雪 & equals=percent%"
            probe.form(base, name)
            self.assertEqual(state["path"], "/_albedo/action/remember")
            self.assertEqual(state["origin"], base)
            self.assertEqual(state["cookie"], "__Host-tab=tab-value")
            self.assertEqual(state["fields"], {"_csrf": ["csrf-value"], "name": [name]})
            self.assertEqual(state["posts"], 1)
            self.assertEqual(state["redirects"], 0)
        finally:
            server.shutdown()
            server.server_close()
            thread.join()


if __name__ == "__main__":
    unittest.main()
