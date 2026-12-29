"""Starts Bolt TV against a pretend receiver and takes pictures of it.

usage: run.py <app> <folder for pictures>

Only for build servers: it replaces Bolt TV's settings.
"""

import http.server
import json
import os
import pathlib
import subprocess
import sys
import threading
import time

CLIP = (pathlib.Path(__file__).parent / "clip.mpegts").read_bytes()
CLIP_SECONDS = 12
CHANNEL = "1:0:1:1:1:1:C00000:0:0:0:"
SETTINGS = {"address": "127.0.0.1:8080", "channel": CHANNEL, "volume": 0.0}


class Web(http.server.BaseHTTPRequestHandler):
    def log_message(self, *_):
        pass

    def do_GET(self):
        if "/about" in self.path:
            answer = {"info": {"brand": "Test", "model": "Box"}}
        elif "/getallservices" in self.path:
            channel = {"servicereference": CHANNEL, "servicename": "Test channel"}
            bouquet = {"servicereference": "b", "servicename": "Test", "subservices": [channel]}
            answer = {"services": [bouquet]}
        elif "/epg" in self.path:
            start = int(time.time()) - 600
            event = {
                "sref": CHANNEL,
                "begin_timestamp": start,
                "duration_sec": 3600,
                "title": "Test programme",
            }
            answer = {"events": [event]}
        else:
            answer = {"inStandby": "true", "isRecording": "false"}
        body = json.dumps(answer).encode()
        self.send_response(200)
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)


class Stream(http.server.BaseHTTPRequestHandler):
    def log_message(self, *_):
        pass

    def do_GET(self):
        self.send_response(200)
        self.end_headers()
        start, sent = time.time(), 0
        try:
            while True:
                for at in range(0, len(CLIP), 1880):
                    self.wfile.write(CLIP[at : at + 1880])
                    sent += 1880
                    ahead = start + sent * CLIP_SECONDS / len(CLIP) - time.time()
                    if ahead > 0:
                        time.sleep(ahead)
        except OSError:
            pass  # The app closed the stream.


def start_receiver():
    for port, handler in ((8080, Web), (8001, Stream)):
        server = http.server.ThreadingHTTPServer(("127.0.0.1", port), handler)
        threading.Thread(target=server.serve_forever, daemon=True).start()


def settings_folder():
    if sys.platform == "win32":
        return pathlib.Path(os.environ["APPDATA"])
    if sys.platform == "darwin":
        return pathlib.Path.home() / "Library" / "Application Support"
    return pathlib.Path(os.environ.get("XDG_CONFIG_HOME", pathlib.Path.home() / ".config"))


def main():
    if not os.environ.get("CI"):
        sys.exit("This replaces Bolt TV's settings, so it only runs on build servers.")
    app, pictures = sys.argv[1], pathlib.Path(sys.argv[2])
    pictures.mkdir(parents=True, exist_ok=True)
    start_receiver()
    folder = settings_folder() / "bolt-tv"
    folder.mkdir(parents=True, exist_ok=True)
    (folder / "config.json").write_text(json.dumps(SETTINGS))
    # After each picture: nothing, nothing, open the guide, open the settings.
    environment = os.environ | {
        "BOLT_SELF_TEST": str(pictures.resolve()),
        "BOLT_SELF_TEST_KEYS": ";;g;Esc s",
        # Build servers have no graphics card.
        "SLINT_WGPU_CPU": "1",
    }
    result = subprocess.run(
        [app], env=environment, timeout=120, capture_output=True, text=True, errors="replace"
    )
    print(result.stdout, result.stderr, sep="\n")
    if result.returncode != 0:
        sys.exit(f"the app ended with {result.returncode}")
    if len(list(pictures.glob("*.pam"))) < 5:
        sys.exit("the app did not draw its window")
    if "Playing" not in result.stdout:
        sys.exit("the app did not play the test channel")


if __name__ == "__main__":
    main()
