#!/usr/bin/env python3
"""Local development runner: keeps one backend and reloads it after source edits."""
from pathlib import Path
import subprocess
import sys
import time

root = Path(__file__).resolve().parent
source = root/'server.py'

python = root/'.venv'/'bin'/'python'

def start():
    return subprocess.Popen([str(python) if python.is_file() else sys.executable, str(source)], cwd=root)

child = start()
stamp = source.stat().st_mtime_ns
try:
    while child.poll() is None:
        time.sleep(.5)
        latest = source.stat().st_mtime_ns
        if latest != stamp:
            child.terminate()
            try:
                child.wait(timeout=4)
            except subprocess.TimeoutExpired:
                child.kill()
                child.wait()
            stamp = latest
            child = start()
except KeyboardInterrupt:
    child.terminate()
    child.wait()
sys.exit(child.returncode or 0)
