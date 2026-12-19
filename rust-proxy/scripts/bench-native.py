"""Run the release binary against local TLS fixtures using a private backup copy."""
import concurrent.futures
import hashlib
import http.client
import json
import math
import os
from pathlib import Path
import secrets
import shutil
import socket
import socketserver
import sqlite3
import ssl
import statistics
import struct
import subprocess
import sys
import tempfile
import threading
import time
import zlib

HOST = "127.0.0.1"
PORT = 20138
MODEL = "cx/gpt-5.6-sol"
BINARY = Path(__file__).resolve().parents[1] / "target/release/omniroute-rust"
HOSTS = ["chatgpt.com", "daily-cloudcode-pa.googleapis.com", "cloudcode-pa.googleapis.com",
         "runtime.us-east-1.kiro.dev", "codewhisperer.us-east-1.amazonaws.com"]


def frame(kind, value):
    headers = b""
    for name, content in [(b":message-type", b"event"), (b":event-type", kind.encode())]:
        headers += bytes([len(name)]) + name + struct.pack(">BH", 7, len(content)) + content
    data = json.dumps(value).encode()
    prefix = struct.pack(">II", len(headers) + len(data) + 16, len(headers))
    message = prefix + struct.pack(">I", zlib.crc32(prefix)) + headers + data
    return message + struct.pack(">I", zlib.crc32(message))


def event(value):
    return b"data: " + json.dumps(value).encode() + b"\n\n"


def response(host, body):
    if host.endswith(("kiro.dev", "amazonaws.com")):
        return "application/vnd.amazon.eventstream", [
            frame("assistantResponseEvent", {"content": "OK"}),
            frame("metadataEvent", {"usage": {"inputTokens": 3, "outputTokens": 2}}),
            frame("messageStopEvent", {"stopReason": "end_turn"})]
    if host.endswith("googleapis.com"):
        return "text/event-stream", [event({"response": {
            "candidates": [{"content": {"parts": [{"text": "OK"}]}, "finishReason": "STOP"}],
            "usageMetadata": {"promptTokenCount": 3, "candidatesTokenCount": 2, "totalTokenCount": 5}}})]
    if "fixture-tool" in body and "function_call_output" not in body:
        chunks = [event({"type": "response.output_item.added", "output_index": 0,
                         "item": {"type": "function_call", "call_id": "call-a", "name": "echo"}})]
        chunks.extend(event({"type": "response.function_call_arguments.delta",
                             "output_index": 0, "delta": arg}) for arg in ['{"x":', '2}'])
    else:
        count = 100 if "fixture-long" in body else 1
        chunks = [event({"type": "response.output_text.delta", "delta": "OK",
                         "output_index": 0, "content_index": 0})] * count
    if "fixture-reason" in body:
        chunks.insert(0, event({"type": "response.reasoning_summary_text.delta", "delta": "summary"}))
    chunks.append(event({"type": "response.completed", "response": {
        "usage": {"input_tokens": 3, "output_tokens": 2, "total_tokens": 5}}}))
    return "text/event-stream", chunks


class Fixture(socketserver.BaseRequestHandler):
    def handle(self):
        self.request.settimeout(15)
        self.request.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
        reader = self.request.makefile("rb")
        method, target, _ = reader.readline().decode().split()
        host = target.split(":")[0]
        if method != "CONNECT" or host not in HOSTS:
            return
        http.client.parse_headers(reader)
        self.request.sendall(b"HTTP/1.1 200 OK\r\n\r\n")
        with self.server.context.wrap_socket(self.request, server_side=True) as conn:
            self.server.connections.append(conn.selected_alpn_protocol())
            stream = conn.makefile("rb")
            while stream.readline():
                length = int(http.client.parse_headers(stream)["Content-Length"])
                body = stream.read(length).decode()
                mime, chunks = response(host, body)
                size = sum(map(len, chunks))
                start = time.perf_counter()
                if "fixture-slow" in body:
                    time.sleep(1.25)
                extra = "x-codex-turn-state: minted\r\nSet-Cookie: private=fixture\r\n" if "fixture-state" in body else ""
                conn.sendall(f"HTTP/1.1 200 OK\r\n{extra}Content-Type: {mime}\r\nContent-Length: {size}\r\n\r\n".encode())
                for index, chunk in enumerate(chunks):
                    if index:
                        time.sleep(.002)
                    conn.sendall(chunk)
                self.server.durations.append(1000 * (time.perf_counter() - start))


class LocalServer(socketserver.ThreadingTCPServer):
    daemon_threads = True

    def handle_error(self, request, client_address):
        self.errors.append(type(sys.exception()).__name__)


def certificates(directory):
    def openssl(*args):
        subprocess.run(["openssl", *args], cwd=directory, check=True, capture_output=True)
    openssl("req", "-x509", "-newkey", "rsa:2048", "-nodes", "-days", "1", "-subj", "/CN=fixture",
            "-keyout", "ca.key", "-out", "ca.pem")
    openssl("req", "-newkey", "rsa:2048", "-nodes", "-subj", "/CN=fixture",
            "-addext", "subjectAltName=" + ",".join("DNS:" + host for host in HOSTS),
            "-keyout", "server.key", "-out", "server.csr")
    openssl("x509", "-req", "-in", "server.csr", "-CA", "ca.pem", "-CAkey", "ca.key",
            "-copy_extensions", "copy", "-days", "1", "-out", "server.pem")
    context = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
    context.load_cert_chain(directory / "server.pem", directory / "server.key")
    context.set_alpn_protocols(["http/1.1"])
    return context


def prepare(backup, directory, key):
    path = directory / "test.sqlite"
    shutil.copyfile(backup, path)
    path.chmod(0o600)
    db = sqlite3.connect(path)
    with db:
        db.execute("UPDATE provider_connections SET is_active=0")
        for provider in ["codex", "antigravity", "kiro"]:
            db.execute("""INSERT INTO provider_connections
                (id,provider,auth_type,name,project_id,access_token,provider_specific_data,created_at,updated_at)
                VALUES(?,?,'oauth','fixture','fixture','fixture','{}',datetime('now'),datetime('now'))""",
                       ("fixture-" + provider, provider))
        db.execute("""INSERT INTO api_keys(id,name,key,key_hash,scopes,created_at)
                   VALUES('fixture','fixture','fixture',?,'["self:usage"]',datetime('now'))""",
                   (hashlib.sha256(key.encode()).hexdigest(),))
    db.close()
    return path


def request(key, path, payload=None, cancel=False, headers=None):
    conn = http.client.HTTPConnection(HOST, PORT, timeout=15)
    start = time.perf_counter()
    def elapsed():
        return 1000 * (time.perf_counter() - start)
    try:
        conn.request("POST" if payload else "GET", path, json.dumps(payload) if payload else None,
                     {**(headers or {}), "Content-Type": "application/json", "x-api-key": key})
        reply = conn.getresponse()
        first = elapsed()
        if reply.status != 200:
            return {"status": reply.status}
        if payload and "fixture-state" in payload["messages"][0]["content"]:
            expected = "minted" if payload["model"] == MODEL else None
            assert reply.getheader("x-codex-turn-state") == expected
            assert reply.getheader("set-cookie") is None
        if not payload or not payload["stream"]:
            return json.load(reply)
        times = []
        text = ""
        for line in reply:
            if line.strip() == b"data: [DONE]":
                break
            if not line.startswith(b"data:"):
                continue
            item = json.loads(line[5:])
            for choice in item["choices"]:
                if delta := choice["delta"].get("content"):
                    times.append(elapsed())
                    text += delta
                    if cancel:
                        return {}
        else:
            raise RuntimeError("missing stream terminal")
        assert text == "OK" * 100
        gaps = sorted(b - a for a, b in zip(times, times[1:]))
        return [first, times[0], elapsed(), *(gaps[math.ceil(p * len(gaps)) - 1] for p in (.5, .95, .99, 1))]
    finally:
        conn.close()


def payload(content, stream=False, model=MODEL):
    return {"model": model, "messages": [{"role": "user", "content": content}], "stream": stream}


def exercise(key, server, pid):
    chat = "/v1/chat/completions"
    models = request(key, "/v1/models?configuredOnly=true&prefix=alias")
    ids = [entry["id"] for entry in models["data"]]
    assert MODEL in ids
    for prefix in ("kr/", "antigravity/", "cx/"):
        model = MODEL if prefix == "cx/" else next(i for i in ids if i.startswith(prefix))
        durations = []
        for _ in range(4):
            start = time.perf_counter()
            result = request(key, chat, payload("short", model=model))
            assert result.get("choices", [{}])[0].get("message", {}).get("content") == "OK", result.get("status")
            durations.append(1000 * (time.perf_counter() - start))
        print(prefix, "cold/warm JSON ms", round(durations[0], 2), round(statistics.median(durations[1:]), 2))
        state_reply = request(key, chat, payload("fixture-state", model=model), headers={"session-id": "pi:fixture"})
        assert state_reply["choices"][0]["message"]["content"] == "OK"
    assert isinstance(request(key, chat, payload("fixture-state fixture-long", True),
                              headers={"session-id": "pi:fixture"}), list)
    print("parallel new_connections median_ms(headers text total p50 p95 p99 max) req/s fixture_ms")
    for width in (1, 4, 8):
        with concurrent.futures.ThreadPoolExecutor(width) as pool:
            for phase in ("ramp", "warm"):
                connections = len(server.connections)
                start = time.perf_counter()
                count = width if phase == "ramp" else 4 * width
                rows = list(pool.map(lambda _: request(key, chat, payload("fixture-long", True)), range(count)))
                duration = time.perf_counter() - start
                assert all(isinstance(row, list) for row in rows)
                print(width, phase, len(server.connections) - connections,
                      [round(statistics.median(col), 2) for col in zip(*rows)],
                      round(count / duration, 1), round(statistics.median(server.durations[-count:]), 2))
    assert set(server.connections) == {"http/1.1"}
    print("idle 3s")
    time.sleep(3)
    before = len(server.connections)
    print("post-idle ms", round(request(key, chat, payload("fixture-long", True))[2], 2),
          "new", len(server.connections) - before)
    previous = len(server.errors)
    request(key, chat, payload("fixture-long", True), cancel=True)
    time.sleep(.4)
    assert len(server.errors) > previous
    print("cancel", server.errors[-1])
    reason = payload("fixture-reason") | {"reasoning_effort": "medium"}
    result = request(key, "/api/v1/chat/completions", reason)
    assert result["choices"][0]["message"]["reasoning_content"] == "summary"
    assert result["usage"]["total_tokens"] == 5
    tool = payload("fixture-tool") | {"tools": [{"type": "function", "function": {
        "name": "echo", "parameters": {"type": "object", "properties": {"x": {"type": "integer"}}}}}]}
    latencies = []
    for _ in range(4):
        start = time.perf_counter()
        reply = request(key, chat, tool)["choices"][0]["message"]
        latencies.append(1000 * (time.perf_counter() - start))
        call = reply["tool_calls"][0]
        assert json.loads(call["function"]["arguments"]) == {"x": 2}
        follow = tool["messages"] + [reply, {"role": "tool", "tool_call_id": call["id"], "content": "2"}]
        assert request(key, chat, tool | {"messages": follow})["choices"][0]["message"]["content"] == "OK"
    history = payload("short")
    for _ in range(40):
        message = request(key, chat, history)["choices"][0]["message"]
        assert message["content"] == "OK"
        history["messages"].extend([message, {"role": "user", "content": "again"}])
    print("tool median ms", round(statistics.median(latencies), 2), "40 turns OK")
    slow = request(key, chat, payload("fixture-long fixture-slow", True))
    assert slow[0] < slow[1] - 100
    print("slow stream ms", slow[:3])
    print(memory_mib(pid))
    print("CPU seconds", cpu_seconds(pid))


def memory_mib(pid):
    memory = Path(f"/proc/{pid}/smaps_rollup").read_text().splitlines()
    return {line.split(":")[0]: round(int(line.split()[1]) / 1024, 2)
            for line in memory if line.startswith(("Rss:", "Pss:"))}


def cpu_seconds(pid):
    ticks = Path(f"/proc/{pid}/stat").read_text().split()
    return sum(map(int, ticks[13:15])) / os.sysconf("SC_CLK_TCK")


def short_json_batches(key, server, pid):
    batch_size = 100
    for _ in range(5):
        connections = len(server.connections)
        cpu = cpu_seconds(pid)
        start = time.perf_counter()
        for _ in range(batch_size):
            result = request(key, "/v1/chat/completions", payload("short"))
            assert result["choices"][0]["message"]["content"] == "OK"
            assert result["usage"]["total_tokens"] == 5
        elapsed = time.perf_counter() - start
        print("warm JSON", batch_size, "ms/request", round(1000 * elapsed / batch_size, 2),
              "CPU ms/request", round(1000 * (cpu_seconds(pid) - cpu) / batch_size, 2),
              memory_mib(pid), "new TLS", len(server.connections) - connections)


def usage_count(db):
    connection = sqlite3.connect(db.as_uri() + "?mode=ro", uri=True)
    try:
        return connection.execute("SELECT count(*) FROM usage_history").fetchone()[0]
    finally:
        connection.close()


def affinity_cases():
    first = payload("initial")
    for fields in [
        {"x-codex-session-id": "a", "x-session-id": "b"},
        {"x-session-id": "b", "x-omniroute-session": "c"},
        {"x-omniroute-session": "c"},
        {"x-codex-session-id": "a"},
    ]:
        yield first | {"session_id": "d"}, fields
    for fields in [
        {"metadata": {"session_id": "d"}, "conversation_id": "e"},
        {"conversation_id": "e", "session_id": "d"},
        {"metadata": {"sessionId": "d"}},
        {"session_id": "d", "prompt_cache_key": "cache"},
        {"prompt_cache_key": "cache"},
        {"session_id": " test with spaces "},
        {"session_id": "x" * 4097},
    ]:
        yield first | fields, {}
    yield first, {}
    yield first | {"messages": [{"role": "system", "content": "system"}] + first["messages"] +
                                [{"role": "assistant", "content": "OK"}, {"role": "user", "content": "next"}]}, {}
    yield payload([{"type": "text", "text": "multi"}, {"type": "text", "text": "part"}]), {}
    yield payload("multi\npart"), {}
    yield payload("a" * 4095 + "\U0001f680"), {}
    yield payload(""), {"session-id": "external"}


def compare_affinity(key, path):
    db = sqlite3.connect(path)
    try:
        with db:
            db.execute("DELETE FROM key_value WHERE namespace='session_account_affinity'")
            db.execute("INSERT OR REPLACE INTO key_value VALUES('settings','sessionAffinityTtlMs','60000')")
            db.execute("UPDATE provider_connections SET priority=1 WHERE id='fixture-codex'")
            db.execute("""INSERT INTO provider_connections
                (id,provider,auth_type,priority,access_token,provider_specific_data,created_at,updated_at)
                VALUES('fixture-peer','codex','oauth',2,'fixture','{}',datetime('now'),datetime('now'))""")
        cases = []
        for body, headers in affinity_cases():
            result = request(key, "/v1/chat/completions", body, headers=headers)
            assert result.get("choices"), len(cases)
            selected = db.execute("""SELECT CASE connection_id WHEN 'fixture-codex' THEN 1
                WHEN 'fixture-peer' THEN 2 END FROM usage_history WHERE api_key_id='fixture'
                ORDER BY rowid DESC LIMIT 1""").fetchone()[0]
            cases.append(dict(body=body, headers=headers, selected=selected))
        pins = db.execute("SELECT key FROM key_value WHERE namespace='session_account_affinity' ORDER BY key")
        digest = hashlib.sha256("\n".join(row[0] for row in pins).encode()).hexdigest()
    finally:
        db.close()
    reference = Path(__file__).resolve().parents[2] / "scripts/test/rust-affinity-reference.mjs"
    subprocess.run(["node", reference], input=json.dumps(dict(cases=cases, digest=digest)),
                   text=True, check=True, timeout=15, env={"PATH": os.environ["PATH"]})


def main(backup, affinity=False):
    with tempfile.TemporaryDirectory() as tmp, LocalServer((HOST, 0), Fixture) as server:
        directory = Path(tmp)
        key = secrets.token_hex(24)
        db = prepare(backup, directory, key)
        server.context = certificates(directory)
        server.connections, server.durations, server.errors = [], [], []
        threading.Thread(target=server.serve_forever, daemon=True).start()
        env = dict(DATA_DIR=tmp, OMNIROUTE_DB_PATH=str(db), RUST_PROXY_HOST=HOST, RUST_PROXY_PORT=str(PORT),
                   REQUIRE_API_KEY="true", OMNIROUTE_TOKEN_REFRESH="off", KIRO_QUOTA_GUARD_INTERVAL_SECS="0",
                   SSL_CERT_FILE=str(directory / "ca.pem"), HTTPS_PROXY=f"http://{HOST}:{server.server_address[1]}")
        with socket.socket() as check:
            check.bind((HOST, PORT))
        with subprocess.Popen([BINARY], env=env, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL) as process:
            try:
                for _ in range(100):
                    assert process.poll() is None
                    try:
                        request(key, "/api/health")
                        break
                    except ConnectionRefusedError:
                        time.sleep(.05)
                if affinity:
                    compare_affinity(key, db)
                    return
                initial = usage_count(db)
                exercise(key, server, process.pid)
                short_json_batches(key, server, process.pid)
                print("usage rows added", usage_count(db) - initial)
            finally:
                process.terminate()
                server.shutdown()
                print("fixture socket outcomes", server.errors)


if __name__ == "__main__":
    main(Path(sys.argv[1]), "--affinity" in sys.argv[2:])
