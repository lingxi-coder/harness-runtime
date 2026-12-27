"""Run a disposable interactive CLI and wait for each scripted turn to settle."""
import fcntl
import json
import os
from pathlib import Path
import pty
import select
import signal
import struct
import sys
import termios
import time


folder, prompts, executable, *args = sys.argv[1:]
root = Path(folder)
turns = json.loads(prompts)
child, master = pty.fork()
if child == 0:
    fcntl.ioctl(0, termios.TIOCSWINSZ, struct.pack("HHHH", 42, 145, 0, 0))
    os.execv(executable, [executable, *args])

(root / "pid").write_text(str(child))
screen = bytearray()


def pump():
    if not select.select([master], [], [], 0.05)[0]:
        return
    try:
        data = os.read(master, 65536)
    except OSError:
        data = b""
    if not data:
        raise EOFError("CLI exited")
    screen.extend(data)
    if b"\x1b[6n" in data:
        os.write(master, b"\x1b[1;1R")


def until(ready, seconds):
    end = time.monotonic() + seconds
    while not ready():
        if time.monotonic() >= end:
            raise TimeoutError("interactive fixture did not settle")
        pump()


def pause(seconds):
    end = time.monotonic() + seconds
    until(lambda: time.monotonic() >= end, seconds + 1)


try:
    until(lambda: "❯".encode() in screen, 30)
    pause(0.28)
    for i, prompt in enumerate(turns):
        # On a busy host the CLI can read the prompt and Return together
        # as a multi-line paste. Wait for the editor to draw our input first.
        start = len(screen)
        os.write(master, prompt.encode())
        first_word = prompt.split()[0].encode()
        until(lambda: screen.find(first_word, start) != -1, 15)
        pause(0.16)
        os.write(master, b"\r")
        until(lambda: (root / ("done-" + str(i))).exists(), 40)
        pause(0.32)
finally:
    try:
        os.write(master, b"\x03")
        pause(0.18)
        os.write(master, b"\x03")
        pause(1.2)
        os.kill(child, signal.SIGTERM)
    except (EOFError, OSError):
        pass
    os.close(master)
    os.waitpid(child, 0)
