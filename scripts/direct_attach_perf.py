#!/usr/bin/env python3
"""Measure direct terminal clients (`terminal session observe|control`) of one binary.

Usage: scripts/direct_attach_perf.py <herdr-binary> [--previews 1,40] [--terminals 40]
       [--seconds 30] [--samples 15] [--rate 30] [--burst 0,64]

Runs an isolated named session with its own config and runtime directories, a
fixed 100x30 geometry and one terminal producing output. Prints one JSON object:
idle CPU, time to the first frame on an idle server, and per preview count the
server CPU, render passes, terminal draws, `pane list` time and key echo time
with and without a burst of concurrent API requests. Everything is stopped and
removed at the end. macOS and Linux.
"""

import argparse
import base64
import json
import os
import re
import shutil
import signal
import socket
import statistics
import subprocess
import tempfile
import threading
import time

COLS, ROWS = 100, 30


def cpu_seconds(pid):
    text = subprocess.run(
        ["ps", "-o", "time=", "-p", str(pid)], capture_output=True, text=True, check=True
    ).stdout.strip()
    days, _, clock = text.rpartition("-")
    total = 0.0
    for part in clock.split(":"):
        total = total * 60 + float(part)
    return total + int(days or 0) * 86400


def summary(samples):
    ordered = sorted(samples)
    return {
        "median_ms": round(statistics.median(ordered) * 1000, 1),
        "min_ms": round(ordered[0] * 1000, 1),
        "max_ms": round(ordered[-1] * 1000, 1),
        "count": len(ordered),
    }


class Session:
    def __init__(self, binary):
        self.binary = os.path.abspath(binary)
        self.name = f"dap{os.getpid()}"
        self.root = tempfile.mkdtemp(prefix="hdap", dir="/var/tmp")
        self.env = {k: v for k, v in os.environ.items() if not k.startswith("HERDR")}
        self.env.update(
            XDG_CONFIG_HOME=f"{self.root}/xdg",
            XDG_STATE_HOME=f"{self.root}/state",
            XDG_RUNTIME_DIR=f"{self.root}/run",
            HERDR_DISABLE_SOUND="1",
            HERDR_RENDER_PROF="1",
            SHELL="/bin/sh",
        )
        for path in ("xdg/herdr", "state", "run"):
            os.makedirs(f"{self.root}/{path}")
        with open(f"{self.root}/xdg/herdr/config.toml", "w") as config:
            config.write("onboarding = false\n[update]\nversion_check = false\nmanifest_check = false\n")
        self.clients = []
        self.server = subprocess.Popen(
            [self.binary, "--session", self.name, "server"],
            env=self.env,
            cwd=self.root,
            stdin=subprocess.DEVNULL,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        self.dir = f"{self.root}/xdg/herdr/sessions/{self.name}"
        deadline = time.monotonic() + 30
        try:
            while self.run("pane", "list", check=False) is None:
                if time.monotonic() > deadline or self.server.poll() is not None:
                    raise SystemExit("server did not become ready")
                time.sleep(0.1)
        except BaseException:
            self.close()
            raise

    def run(self, *args, check=True):
        done = subprocess.run(
            [self.binary, "--session", self.name, *args],
            env=self.env,
            cwd=self.root,
            capture_output=True,
            text=True,
        )
        if done.returncode != 0:
            if check:
                raise SystemExit(f"{args}: {done.stderr or done.stdout}")
            return None
        return json.loads(done.stdout) if done.stdout.strip().startswith("{") else {}

    def workspace(self):
        pane = self.run("workspace", "create", "--cwd", self.root, "--no-focus")
        return pane["result"]["root_pane"]

    def client(self, mode, terminal_id):
        client = subprocess.Popen(
            [self.binary, "--session", self.name, "terminal", "session", mode,
             terminal_id, "--cols", str(COLS), "--rows", str(ROWS)],
            env=self.env,
            cwd=self.root,
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.DEVNULL,
        )
        self.clients.append(client)
        return client

    def close_clients(self):
        for client in self.clients:
            client.kill()
        for client in self.clients:
            client.wait()
            client.stdin.close()
            client.stdout.close()
        self.clients.clear()

    def api(self, method, params=None):
        with socket.socket(socket.AF_UNIX) as stream:
            stream.connect(f"{self.dir}/herdr.sock")
            request = {"id": "perf", "method": method, "params": params or {}}
            stream.sendall(json.dumps(request).encode() + b"\n")
            data = b""
            while not data.endswith(b"\n"):
                chunk = stream.recv(1 << 16)
                if not chunk:
                    break
                data += chunk
            return data

    def prof(self, offset):
        """Sums the render profiler windows written to the server log since `offset`."""
        counters, draws = {}, 0
        path = f"{self.dir}/herdr-server.log"
        with open(path, encoding="utf-8", errors="replace") as log:
            log.seek(offset)
            text = re.sub(r"\x1b\[[0-9;]*m", "", log.read())
        for line in text.splitlines():
            if "render.prof" not in line:
                continue
            for name, value in re.findall(r"([a-z_.]+)=(\d+)(?=[,\" ]|$)", line):
                counters[name] = counters.get(name, 0) + int(value)
            for value in re.findall(r"render_terminal_virtual=count:(\d+)", line):
                draws += int(value)
        return {
            "server_passes": counters.get("full_render.invoke", 0),
            "terminal_draws": draws,
            "loop_ticks": counters.get("loop.tick", 0),
        }

    def log_size(self):
        return os.path.getsize(f"{self.dir}/herdr-server.log")

    def close(self):
        self.close_clients()
        self.run("session", "stop", self.name, check=False)
        try:
            self.server.wait(10)
        except subprocess.TimeoutExpired:
            self.server.send_signal(signal.SIGTERM)
            self.server.wait(10)
        self.run("session", "delete", self.name, check=False)
        shutil.rmtree(self.root, ignore_errors=True)


def drain(client):
    threading.Thread(target=lambda: all(iter(client.stdout.readline, b"")), daemon=True).start()


def first_frames(session, terminal_id, samples):
    times = []
    for index in range(samples):
        # Spread the starts over the loop's old 250 ms accept interval.
        time.sleep(0.4 + (index * 37 % 250) / 1000)
        started = time.monotonic()
        client = session.client("observe", terminal_id)
        client.stdout.readline()
        times.append(time.monotonic() - started)
        session.close_clients()
    return summary(times)


def key_echo(session, control, frames, samples, burst):
    """Time from writing a key to `control` until a frame carries its echo."""
    times = []
    for index in range(samples):
        key = "abcdefghijklmnopqrstuvwxyz"[index % 26]
        while not frames.empty():
            frames.get()
        workers = [
            threading.Thread(target=session.api, args=("pane.list",)) for _ in range(burst)
        ]
        for worker in workers:
            worker.start()
        started = time.monotonic()
        line = json.dumps({"type": "terminal.input", "text": key}) + "\n"
        control.stdin.write(line.encode())
        control.stdin.flush()
        while True:
            seen, data = frames.get(timeout=20)
            if key.encode() in data:
                times.append(seen - started)
                break
        for worker in workers:
            worker.join()
        time.sleep(0.15)
    return summary(times)


def main():
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("binary")
    parser.add_argument("--previews", default="1,40")
    parser.add_argument("--terminals", type=int, default=40)
    parser.add_argument("--seconds", type=float, default=30)
    parser.add_argument("--samples", type=int, default=15)
    parser.add_argument("--rate", type=int, default=30)
    parser.add_argument("--burst", default="0,64")
    args = parser.parse_args()

    result = {"binary": args.binary, "load_before": os.getloadavg()}
    session = Session(args.binary)
    try:
        first = session.workspace()
        time.sleep(2)
        offset, cpu, started = session.log_size(), cpu_seconds(session.server.pid), time.monotonic()
        time.sleep(args.seconds)
        elapsed = time.monotonic() - started
        result["idle_cpu_percent"] = round(
            (cpu_seconds(session.server.pid) - cpu) / elapsed * 100, 2
        )
        time.sleep(1.2)
        result["idle_loop_ticks"] = session.prof(offset)["loop_ticks"]
        result["first_frame"] = first_frames(session, first["terminal_id"], args.samples)

        # terminal 0: output producer, terminal 1: `cat` for key echo, rest idle.
        terminals = [first] + [session.workspace() for _ in range(args.terminals - 1)]
        gate = f"{session.root}/gate"
        producer = os.path.join(os.path.dirname(os.path.abspath(__file__)), "release_perf_producer.pl")
        session.run("pane", "run", terminals[0]["pane_id"], f"{producer} {args.rate} {gate} p0")
        session.run("pane", "run", terminals[1]["pane_id"], "stty -echo -icanon; exec cat")
        open(gate, "w").close()
        time.sleep(3)

        result["previews"] = {}
        for count in [int(value) for value in args.previews.split(",")]:
            for pane in terminals[:count]:
                drain(session.client("observe", pane["terminal_id"]))
            time.sleep(4)
            offset, cpu, started = (
                session.log_size(),
                cpu_seconds(session.server.pid),
                time.monotonic(),
            )
            time.sleep(args.seconds)
            elapsed = time.monotonic() - started
            entry = {
                "cpu_percent": round(
                    (cpu_seconds(session.server.pid) - cpu) / elapsed * 100, 2
                ),
                "seconds": round(elapsed, 1),
                **session.prof(offset),
            }
            lists = []
            for _ in range(args.samples):
                started = time.monotonic()
                session.api("pane.list")
                lists.append(time.monotonic() - started)
                time.sleep(0.05)
            entry["pane_list"] = summary(lists)

            import queue

            control, frames = session.client("control", terminals[1]["terminal_id"]), queue.Queue()

            def read_frames(stream=control.stdout, frames=frames):
                for line in iter(stream.readline, b""):
                    message = json.loads(line)
                    frames.put((time.monotonic(), base64.b64decode(message.get("bytes", ""))))

            threading.Thread(target=read_frames, daemon=True).start()
            time.sleep(1)
            for burst in [int(value) for value in args.burst.split(",")]:
                entry[f"key_echo_burst_{burst}"] = key_echo(
                    session, control, frames, args.samples, burst
                )
            result["previews"][count] = entry
            session.close_clients()
            time.sleep(1)
    finally:
        session.close()
    result["load_after"] = os.getloadavg()
    print(json.dumps(result, indent=1))


if __name__ == "__main__":
    main()
