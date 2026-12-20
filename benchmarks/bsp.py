"""Headless BSP 2.1 import. Every method must reply, including unsupported ones."""

import json
import queue
import subprocess
import threading
import time

# IntelliJ IDEA 2026.3.2 trace on the small fixture. Requests in each group
# are pipelined. The additional metadata in #111 is timed separately.
METHODS = (
    "sources",
    "dependencySources",
    "resources",
    "outputPaths",
    "scalacOptions",
    "javacOptions",
)
EXTRA = ("dependencyModules", "jvmRunEnvironment", "jvmTestEnvironment")


def read_message(stream):
    while line := stream.readline():
        if line.lower().startswith(b"content-length:"):
            length = int(line.split(b":", 1)[1])
            while True:
                header = stream.readline()
                if not header:
                    raise EOFError("Incomplete BSP header")
                if not header.strip():
                    break
            data = stream.read(length)
            if len(data) != length:
                raise EOFError("Incomplete BSP body")
            return json.loads(data)
    raise EOFError("BSP server disconnected")


class Client:
    def __init__(self, argv, tree, env, log):
        self.pending = queue.Queue()
        self.counter = 0
        self.process = subprocess.Popen(
            argv,
            cwd=tree,
            env=env,
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=log,
        )
        threading.Thread(target=self.reader, daemon=True).start()

    def reader(self):
        try:
            while True:
                self.pending.put(read_message(self.process.stdout))
        except (OSError, EOFError, ValueError) as exc:
            self.pending.put(exc)

    def send(self, **message):
        data = json.dumps(dict(jsonrpc="2.0", **message)).encode()
        self.process.stdin.write(f"Content-Length: {len(data)}\r\n\r\n".encode() + data)
        self.process.stdin.flush()

    def request(self, method, params):
        return self.group({method: params})[method]

    def group(self, calls):
        pending = {}
        results = {}
        for method, params in calls.items():
            self.counter += 1
            pending[self.counter] = method
            self.send(id=self.counter, method=method, params=params)
        deadline = time.monotonic() + 180
        while pending:
            msg = self.pending.get(timeout=max(0, deadline - time.monotonic()))
            if isinstance(msg, Exception):
                raise msg
            if "method" in msg:
                if "id" in msg:
                    self.send(
                        id=msg["id"],
                        error={"code": -32601, "message": "Unsupported client method"},
                    )
                continue
            if msg.get("id") not in pending:
                raise ValueError("Mismatched BSP response")
            method = pending.pop(msg["id"])
            if "error" in msg:
                raise ValueError(f"{method}: {msg['error']}")
            results[method] = msg.get("result")
        return results

    def initialize(self, tree):
        info = self.request(
            "build/initialize",
            {
                "displayName": "IntelliJ IDEA",
                "version": "2026.3",
                "bspVersion": "2.1.0",
                "rootUri": tree.as_uri(),
                "capabilities": {"languageIds": ["scala", "java"]},
            },
        )
        self.send(method="build/initialized", params={})
        self.capabilities = info["capabilities"]
        return info

    def metadata(self, targets, methods):
        calls = {}
        replies = dict.fromkeys(methods)
        for method in methods:
            if method not in (
                "sources",
                "scalacOptions",
                "javacOptions",
            ) and not self.capabilities.get(method + "Provider"):
                continue
            ids = [
                t["id"]
                for t in targets
                if (
                    method == "scalacOptions"
                    and "scala" in t["languageIds"]
                    or method == "javacOptions"
                    and "java" in t["languageIds"]
                    and "scala" not in t["languageIds"]
                    or method not in ("scalacOptions", "javacOptions")
                )
            ]
            if ids:
                calls["buildTarget/" + method] = {"targets": ids}
        for method, response in self.group(calls).items():
            replies[method.split("/")[1]] = response["items"]
        return replies

    def sync(self):
        targets = self.request("workspace/buildTargets", {})["targets"]
        if not targets:
            raise ValueError("No BSP targets")
        replies = self.metadata(targets, METHODS)
        if not replies["sources"] or not replies["scalacOptions"]:
            raise ValueError("No source or compiler metadata from BSP")
        return {"targets": targets, **replies}

    def close(self):
        try:
            if self.process.poll() is not None:
                return
            self.request("build/shutdown", {})
            self.send(method="build/exit", params={})
        finally:
            self.process.stdin.close()
            try:
                self.process.wait(timeout=15)
            except subprocess.TimeoutExpired:
                self.process.terminate()
                self.process.wait(timeout=10)
            self.process.stdout.close()
