#!/usr/bin/env python3
"""Exercise isolated native-daemon lifecycle and IPC without pairing a peer."""
import argparse
import json
import os
from pathlib import Path
import signal
import socket
import subprocess
import time


def free_port():
    with socket.socket() as listener:
        listener.bind(("127.0.0.1", 0))
        return listener.getsockname()[1]


class Client:
    def __init__(self, endpoint):
        info = json.loads(endpoint.read_text())
        self.stream = socket.create_connection(tuple(info["address"].rsplit(":", 1)), 2)
        self.stream.settimeout(5)
        self.file = self.stream.makefile("rwb")
        assert self.request("Hello", {"token": info["token"], "client": "lifecycle-check"})["type"] == "HelloAck"

    def request(self, kind, payload=None):
        message = {"type": kind}
        if payload is not None:
            message["payload"] = payload
        self.file.write((json.dumps(message) + "\n").encode())
        self.file.flush()
        line = self.file.readline(16 * 1024 * 1024)
        if not line:
            raise RuntimeError("IPC closed unexpectedly")
        return json.loads(line)

    def close(self):
        self.file.close()
        self.stream.close()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--daemon", required=True, type=Path)
    parser.add_argument("--evidence", required=True, type=Path)
    args = parser.parse_args()
    root = args.evidence.resolve()
    root.mkdir(parents=True, exist_ok=False)
    for name in ["config", "runtime", "logs"]:
        (root / name).mkdir()
    ports = [free_port(), free_port()]
    while ports[0] == ports[1]:
        ports[1] = free_port()
    config_path = root / "config/config.json"
    config_path.write_text(json.dumps({"device_name": "FreeSync Lifecycle Check", "pairing_port": ports[0], "session_port": ports[1], "sharing_paused": True}))
    env = dict(os.environ, FREESYNC_CONFIG_DIR=str(root / "config"), FREESYNC_RUNTIME_DIR=str(root / "runtime"), FREESYNC_LOG_DIR=str(root / "logs"))
    endpoint = root / "runtime/freesyncd.endpoint.json"
    output = (root / "daemon-output.log").open("wb")
    processes = []
    client = None
    checks = []

    def start():
        process = subprocess.Popen([str(args.daemon.resolve())], env=env, stdout=output, stderr=subprocess.STDOUT)
        processes.append(process)
        deadline = time.monotonic() + 15
        while time.monotonic() < deadline:
            if process.poll() is not None:
                raise RuntimeError(f"daemon exited during startup with {process.returncode}")
            try:
                return process, Client(endpoint)
            except (OSError, ValueError, AssertionError):
                time.sleep(0.1)
        raise TimeoutError("authenticated IPC did not become ready")

    try:
        process, client = start()
        runtime = client.request("GetRuntimeInfo")["payload"]["info"]
        assert runtime["sharing_paused"] is True
        assert [runtime["pairing_port"], runtime["session_port"]] == ports
        checks.append("authenticated IPC exposes actual ports and restored paused state")
        owned_endpoint = endpoint.read_bytes()
        duplicate = subprocess.run([str(args.daemon.resolve())], env=env, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, timeout=10)
        assert duplicate.returncode != 0
        assert endpoint.read_bytes() == owned_endpoint
        assert client.request("GetStatus")["type"] == "Status"
        checks.append("duplicate daemon rejected without replacing the live endpoint")
        status = client.request("GetStatus")["payload"]
        layout = {"devices": [{"device_id": status["device_id"], "x": 0, "y": 0, "width": 1920, "height": 1080, "enabled": True}]}
        assert client.request("SetLayout", {"layout": layout})["type"] == "Layout"
        invalid = {"devices": layout["devices"] * 2}
        assert client.request("SetLayout", {"layout": invalid})["type"] == "Error"
        assert client.request("GetLayout")["payload"]["layout"] == layout
        checks.append("valid layout saved and invalid update preserves the current layout")
        assert client.request("SetSharingPaused", {"paused": False})["type"] == "SharingUpdated"
        assert client.request("GetRuntimeInfo")["payload"]["info"]["sharing_paused"] is False
        assert client.request("SetSharingPaused", {"paused": True})["type"] == "SharingUpdated"
        assert json.loads(config_path.read_text())["sharing_paused"] is True
        assert client.request("ListSessions")["payload"]["sessions"] == []
        checks.append("pause and resume confirmed through IPC and persisted configuration")
        client.close()
        client = None
        process.send_signal(signal.SIGTERM)
        process.wait(timeout=10)
        assert process.returncode == 0
        assert not endpoint.exists()
        checks.append("graceful shutdown removes only its published endpoint")
        process, client = start()
        assert client.request("GetLayout")["payload"]["layout"] == layout
        assert client.request("GetRuntimeInfo")["payload"]["info"]["sharing_paused"] is True
        assert client.request("GetStatus")["payload"]["device_id"] == status["device_id"]
        checks.append("restart restores layout, pause state, and stable device identity")
        result = {"passed": True, "checks": checks, "scope": "isolated native daemon and authenticated loopback IPC, no peer or input injection"}
        (root / "summary.json").write_text(json.dumps(result, indent=2) + "\n")
        print(json.dumps(result, indent=2))
    finally:
        if client:
            client.close()
        for process in processes:
            if process.poll() is None:
                process.terminate()
                try:
                    process.wait(timeout=10)
                except subprocess.TimeoutExpired:
                    process.kill()
                    process.wait(timeout=5)
        output.close()


if __name__ == "__main__":
    main()
