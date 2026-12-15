"""Exercise real local settings routes on disposable signal and desk instances."""
import argparse
import contextlib
import http.client
import json
import os
from pathlib import Path
import secrets
import socket
import subprocess
import tempfile
import time


def exercise(binary, root, mode):
    with socket.socket() as listener:
        listener.bind(("127.0.0.1", 0))
        port = listener.getsockname()[1]
    config = root / "config.toml"
    config.write_text(
        f'[system]\nport={port}\nlisten_addr_ipv4="127.0.0.1"\nenable_ipv6=false\n'
        'manager_enabled=false\ntelemetry_consent=false\n[turn]\nenable_turn=false\n'
    )
    config.chmod(0o600)
    bootstrap = secrets.token_urlsafe(32)
    credentials = dict(username="owner", password=secrets.token_urlsafe(32))
    base = "/api/desk/settings"
    cookie = ""

    def call(path, data=None, *, method=None, success=True):
        nonlocal cookie
        conn = http.client.HTTPConnection("127.0.0.1", port, timeout=15)
        try:
            conn.request(method or ("POST" if data is not None else "GET"), path,
                         None if data is None else json.dumps(data),
                         {"Origin": f"http://127.0.0.1:{port}", "Content-Type": "application/json",
                          "Cookie": cookie})
            response = conn.getresponse()
            doc = json.loads(response.read())
            if path == "/api/auth/login":
                cookie = response.getheader("Set-Cookie").split(";")[0]
            assert doc["success"] == success, (path, doc.get("code"))
            return doc.get("data")
        finally:
            conn.close()

    @contextlib.contextmanager
    def running():
        env = {**os.environ, "LAD_BOOTSTRAP_TOKEN": bootstrap, "LAD_COOKIE_SECURE": "false"}
        command = [binary, "--startup-mode", mode, "--config-file-path", str(config), "--hidden"]
        with (root / "host.log").open("ab") as log:
            proc = subprocess.Popen(command, env=env, cwd=root, stdout=log, stderr=log)
            try:
                for _ in range(120):
                    assert proc.poll() is None, "fixture host exited"
                    try:
                        call("/api/init/requirements")
                        break
                    except OSError:
                        time.sleep(.25)
                else:
                    raise AssertionError("fixture startup timed out")
                yield
            finally:
                proc.terminate()
                try:
                    proc.wait(timeout=6)
                except subprocess.TimeoutExpired:
                    proc.kill()
                    proc.wait()

    def custom():
        return {e["key"] for e in call(base + "/catalog?view=customized")["entries"]}

    def manager(revision, value, success=True):
        call(base + "/outbound", dict(manager_enabled=value, manager=dict(expected_revision=revision)),
             method="PATCH", success=success)

    with running():
        args = dict(**credentials, telemetry_consent=False, bootstrap_token=bootstrap)
        host = dict(host_access_indicator_enabled=True, ai_exec_enabled=False)
        if mode == "signaling":
            call("/api/init", dict(**args, host=host), success=False)
        else:
            args["host"] = host
        call("/api/init", args)
        call(base + "/catalog", success=False)
        call("/api/auth/login", credentials)
        catalog = call(base + "/catalog")["entries"]
        entries = {e["key"]: e for e in catalog}
        assert len(entries) == len(catalog)
        assert not {"local_signaling_token", "manager_api_token", "signaling_token"}.intersection(call(base))
        call(base + "/log", {"log_retention_days": 0}, method="PATCH")
        call(base, {"port": port}, method="PATCH")
        assert call(base + "/log")["log_retention_days"] == 0
        if mode == "signaling":
            key = "system.manager_enabled"
            assert entries[key]["access"] == "inapplicable"
            assert "origin" not in entries[key] and key not in custom()
            call(base + "/outbound", success=False)
            call(base + "/flags", {"worker_heartbeat_watchdog_enabled": True}, method="PATCH", success=False)
            assert "static_auth_secret" not in call(base + "/turn")
            return

        initial = call(base + "/outbound")
        revision = initial["manager_revision"]
        for value in [None, True, False, None]:
            manager(revision, value)
            snapshot = call(base + "/outbound")
            assert snapshot.get("manager_enabled") == value
            assert snapshot["signaling_revision"] == initial["signaling_revision"]
            assert ("system.manager_enabled" in custom()) == (value is not None)
            manager(revision, True, success=False)
            revision = snapshot["manager_revision"]
        assert "manager_enabled =" not in config.read_text()
        for key, setting in call(base + "/flags").items():
            assert entries[key]["access"] == "editable"
            value = setting.get("default")
            if value is None:
                value = 4000000 if key.endswith("_bps") else 30
            call(base + "/flags", {key: value}, method="PATCH")
            assert key in custom() and call(base + "/flags")[key]["override"] == value, key
            call(base + "/flags", {key: None}, method="PATCH")
            assert key not in custom(), key
        call(base + "/flags", {"h264_encoder_gop": 55}, method="PATCH")
        call(base + "/log", {"log_retention_days": 5}, method="PATCH")
        assert call(base + "/flags")["h264_encoder_gop"]["override"] == 55

    with running():
        call("/api/auth/login", credentials)
        assert call(base + "/flags")["h264_encoder_gop"]["override"] == 55
        stale = initial["manager_revision"]
        assert call(base + "/outbound")["manager_revision"] != stale
        manager(stale, True, success=False)
        call("/api/connection/verify", dict(target="manager", expected_revision=stale), success=False)
        assert "system.manager_enabled" not in custom()
        call(base + "/flags", {"h264_encoder_gop": None}, method="PATCH")
        assert "h264_encoder_gop" not in custom()


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    binary = parser.parse_args().binary.resolve(strict=True)
    for mode in ("signaling", "desk-server"):
        with tempfile.TemporaryDirectory(prefix="desk-settings-") as directory:
            exercise(binary, Path(directory).resolve(), mode)
        print(mode, "settings passed")
