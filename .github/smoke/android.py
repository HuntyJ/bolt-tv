"""Starts Bolt TV in an Android emulator, against a pretend receiver.

usage: android.py <apk> <folder for pictures>

The app has to be built with BOLT_DEBUGGABLE=1. Only for emulators: it removes
Bolt TV and its settings first.
"""

import json
import pathlib
import struct
import subprocess
import sys
import time

import run

APP = "io.github.huntyj.bolttv"


def find_emulator():
    """Never a television that happens to be connected. "adb -e" would take one."""
    lines = subprocess.check_output(["adb", "devices"], text=True).splitlines()
    names = [line.split()[0] for line in lines if line.startswith("emulator-")]
    if len(names) != 1:
        sys.exit(f"this needs exactly one emulator, not {len(names)}")
    return names[0]


def adb(*command, **options):
    return subprocess.run(
        ["adb", "-s", EMULATOR, *command], capture_output=True, timeout=120, **options
    )


def shell(command, **options):
    return adb("shell", command, **options).stdout.decode(errors="replace").strip()


class Picture:
    def __init__(self):
        data = adb("exec-out", "screencap", check=True).stdout
        self.width, self.height = struct.unpack_from("<II", data)
        self.pixels = data[len(data) - self.width * self.height * 4 :]

    def save(self, path):
        head = f"P7\nWIDTH {self.width}\nHEIGHT {self.height}\nDEPTH 4\nMAXVAL 255\n"
        path.write_bytes(head.encode() + b"TUPLTYPE RGB_ALPHA\nENDHDR\n" + self.pixels)

    def at(self, x, y):
        """The colour at a place given as parts of the screen, from 0 to 1."""
        place = 4 * (int(y * self.height) * self.width + int(x * self.width))
        return tuple(self.pixels[place : place + 3])

    def is_channel(self):
        """Whether the bars of the test channel are there, with nothing in front."""
        bars = ((0.03, 0.4, (1, 0, 0)), (0.28, 0.2, (0, 1, 0)), (0.42, 0.25, (1, 1, 0)))
        bars += ((0.56, 0.15, (0, 0, 1)), (0.95, 0.75, (0, 1, 1)))
        return all(
            tuple(int(part > 128) for part in self.at(x, y)) == bar for x, y, bar in bars
        )

    def dark(self):
        """How much of the screen is dark, as the menus are, from 0 to 1."""
        places = range(0, len(self.pixels) - 4, 4 * 997)
        return sum(max(self.pixels[at : at + 3]) < 80 for at in places) / len(places)


def wait_for(what, seconds, check):
    end = time.monotonic() + seconds
    while time.monotonic() < end:
        if check():
            print(f"{what}: yes, after {seconds - end + time.monotonic():.0f} s", flush=True)
            return
        time.sleep(1)
    raise AssertionError(f"{what}: not within {seconds} s")


def check(pictures):
    def take(name):
        picture = Picture()
        picture.save(pictures / f"{name}.pam")
        return picture

    def is_playing():
        first = Picture()
        time.sleep(0.5)
        second = Picture()
        return first.is_channel() and second.is_channel() and first.pixels != second.pixels

    shell(f"am start -n {APP}/android.app.NativeActivity")
    wait_for("the app runs", 20, lambda: shell(f"pidof {APP}"))
    process = shell(f"pidof {APP}")
    wait_for("the channel plays", 90, is_playing)
    # The menus may take longer than the picture.
    time.sleep(20)
    take("1-playing")
    for name, key in (
        ("2-channels", "DPAD_LEFT"),
        ("3-options", "DPAD_CENTER"),
        ("4-guide", "G"),
        ("5-settings", "S"),
    ):
        shell(f"input keyevent {key}")
        wait_for(f"{name} opens", 30, lambda: Picture().dark() > 0.25)
        time.sleep(1)
        take(name)
        shell("input keyevent BACK")
        wait_for(f"{name} closes", 30, is_playing)
    take("6-playing")
    if shell(f"pidof {APP}") != process:
        raise AssertionError("the app stopped on the way")


def main():
    apk, pictures = sys.argv[1], pathlib.Path(sys.argv[2])
    pictures.mkdir(parents=True, exist_ok=True)
    run.start_receiver()
    # The app then finds the receiver at its own address.
    for port in (8080, 8001):
        adb("reverse", f"tcp:{port}", f"tcp:{port}", check=True)
    adb("uninstall", APP)
    adb("install", apk, check=True)
    shell(
        f"run-as {APP} sh -c 'mkdir -p files && cat > files/config.json'",
        input=json.dumps(run.SETTINGS).encode(),
        check=True,
    )
    adb("logcat", "-c")
    try:
        check(pictures)
    except AssertionError as problem:
        Picture().save(pictures / "problem.pam")
        sys.exit(str(problem))
    finally:
        log = adb("logcat", "-d").stdout
        (pictures / "log.txt").write_bytes(log)


EMULATOR = find_emulator()
main()
