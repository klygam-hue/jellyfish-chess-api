# SPDX-License-Identifier: GPL-3.0-or-later
"""HTTP contract checks against the release Rust binary."""

import json
import os
from pathlib import Path
import secrets
import socket
import subprocess
import time
import unittest
from urllib.error import HTTPError, URLError
from urllib.request import ProxyHandler, Request, build_opener

ROOT = Path(__file__).resolve().parents[1]
BINARY = ROOT / "rust-api" / "target" / "release" / ("jellyfish-api.exe" if os.name == "nt" else "jellyfish-api")


@unittest.skipUnless(BINARY.is_file() and (ROOT / "native/build/build.json").is_file(),
                     "Build the native library and the release Rust API first")
class RustApiTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        super().setUpClass()
        with socket.socket() as sock:
            sock.bind(("127.0.0.1", 0))
            port = sock.getsockname()[1]
        cls.token = secrets.token_urlsafe(24)
        cls.base = f"http://127.0.0.1:{port}"
        cls.opener = build_opener(ProxyHandler({}))
        cls.server = subprocess.Popen([str(BINARY), "--port", str(port)], cwd=ROOT,
                                      stdout=subprocess.DEVNULL, env=dict(os.environ, JELLYFISH_API_TOKEN=cls.token))
        cls.addClassCleanup(cls.stop)
        deadline = time.monotonic() + 8
        while time.monotonic() < deadline and cls.server.poll() is None:
            try:
                if cls.request("/v1/health")[0] == 200:
                    return
            except URLError:
                time.sleep(.1)
        raise RuntimeError("The Rust API failed to start")

    @classmethod
    def stop(cls):
        if cls.server.poll() is None:
            cls.server.terminate()
            cls.server.wait(timeout=5)

    @classmethod
    def request(cls, path, body=None, *, auth=True):
        headers = {"Content-Type": "application/json"}
        if auth:
            headers["Authorization"] = f"Bearer {cls.token}"
        if isinstance(body, dict):
            body = json.dumps(body).encode()
        request = Request(cls.base + path, data=body, headers=headers)
        try:
            with cls.opener.open(request, timeout=5) as response:
                return response.status, json.load(response)
        except HTTPError as error:
            with error:
                return error.code, json.load(error)

    def test_analysis_returns_plan_and_search_for_the_current_position(self):
        status, data = self.request("/v1/analyze", {"moves": ["e4", "e7e5"], "request_id": "game-1", "max_depth": 3})
        self.assertEqual(status, 200)
        self.assertEqual(data["request_id"], "game-1")
        self.assertEqual(data["plan"]["goal"], "develop")
        self.assertEqual(data["search"]["best_move"], data["search"]["variation"][0])
        self.assertEqual(data["search"]["depth"], 3)
        self.assertEqual(data["search"]["max_depth"], 3)

    def test_depth_choices_accept_auto_and_preserve_the_default(self):
        terminal_in_one = "7k/5Q2/6K1/8/8/8/8/8 w - - 0 1"
        for options, expected in (({}, 64), ({"max_depth": None}, None),
                                  ({"max_depth": 95}, 95), ({"max_depth": 96}, 96),
                                  ({"max_depth": 190}, 190), ({"max_depth": 256}, 256),
                                  ({"max_depth": 380}, 380)):
            with self.subTest(options=options):
                status, data = self.request("/v1/analyze", {"fen": terminal_in_one, **options})
                self.assertEqual(status, 200)
                self.assertEqual(data["search"]["max_depth"], expected)
                self.assertEqual(data["search"]["depth"], 1)
        for invalid in (0, 381, 1.5, True, "8"):
            with self.subTest(invalid=invalid):
                self.assertEqual(self.request("/v1/analyze", {"max_depth": invalid})[0], 400)

    def test_request_boundaries_reject_invalid_unauthorized_and_oversize_input(self):
        self.assertEqual(self.request("/v1/health", auth=False)[0], 401)
        self.assertEqual(self.request("/v1/plan", {"moves": ["e2e5"]})[0], 400)
        self.assertEqual(self.request("/v1/plan", b" " * (32 * 1024 + 1))[0], 413)
