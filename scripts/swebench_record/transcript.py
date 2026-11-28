import base64
import hashlib
import json
import os
import threading
import time
from collections import namedtuple

Reconstructed = namedtuple("Reconstructed", "seq body byte_exact")
MAX_HEADS = 16


def dumps(value):
    return json.dumps(value, separators=(",", ":"), ensure_ascii=False)


def sha256(data):
    return hashlib.sha256(data).hexdigest()


class EventLog:
    def __init__(self, path):
        self.lock = threading.Lock()
        self.path = path
        with open(path, "ab"):
            pass
        directory = os.open(os.path.dirname(os.path.abspath(path)), os.O_RDONLY)
        try:
            os.fsync(directory)
        finally:
            os.close(directory)

    def append(self, event, sync=True):
        line = dumps({"t": round(time.time(), 3), **event}).encode(
            "utf-8", "backslashreplace"
        )
        with self.lock, open(self.path, "a+b") as handle:
            if handle.seek(0, os.SEEK_END):
                handle.seek(-1, os.SEEK_END)
                if handle.read(1) != b"\n":
                    line = b"\n" + line
            handle.write(line + b"\n")
            handle.flush()
            if sync:
                os.fsync(handle.fileno())


def read_events(path):
    with open(path, "rb") as handle:
        lines = handle.read().split(b"\n")
    torn = lines.pop()
    events = []
    for number, line in enumerate(lines, 1):
        if not line:
            continue
        try:
            events.append(json.loads(line))
        except ValueError as error:
            raise ValueError(f"{path}: corrupt line {number}: {error}") from error
    if torn:
        try:
            events.append(json.loads(torn))
        except ValueError:
            pass
    return events


def encode_bytes(data):
    try:
        return {"body": data.decode("utf-8")}
    except UnicodeDecodeError:
        return {"body_b64": base64.b64encode(data).decode("ascii")}


def decode_bytes(event):
    if "body_b64" in event:
        return base64.b64decode(event["body_b64"])
    return event.get("body", "").encode("utf-8")


def unique_keys(pairs):
    value = dict(pairs)
    if len(value) != len(pairs):
        raise ValueError("duplicate key")
    return value


def parse_chat(data):
    try:
        value = json.loads(data.decode("utf-8"), object_pairs_hook=unique_keys)
        if not isinstance(value, dict) or not isinstance(value.get("messages"), list):
            return None
        dumps(value).encode("utf-8")
    except (ValueError, RecursionError):
        return None
    return value


def prefix_digest(serialised):
    return sha256("\n".join(serialised).encode("utf-8"))


def common_length(left, right):
    count = 0
    for a, b in zip(left, right):
        if a != b:
            break
        count += 1
    return count


class RequestEncoder:
    def __init__(self):
        self.heads = []
        self.seen_rest = set()

    def encode(self, seq, data):
        value = parse_chat(data)
        digest = sha256(data)
        if value is None:
            return {"kind": "raw", "body_sha256": digest, **encode_bytes(data)}
        messages = value["messages"]
        serialised = [dumps(m) for m in messages]
        base, base_messages, shared = None, [], 0
        for head_seq, head in self.heads:
            length = common_length(head, serialised)
            if base is None or length >= shared:
                base, base_messages, shared = head_seq, head, length
        rest = {k: v for k, v in value.items() if k != "messages"}
        rest_digest = sha256(dumps(rest).encode("utf-8"))
        rebuilt = dumps(value).encode("utf-8")
        encoded = {
            "kind": "chat",
            "body_sha256": digest,
            "keys": list(value),
            "rest_sha256": rest_digest,
            "base": base,
            "base_len": len(base_messages),
            "prefix_len": shared,
            "prefix_sha256": prefix_digest(serialised[:shared]),
            "prefix_changed": shared < len(base_messages),
            "messages": messages[shared:],
            "byte_exact": rebuilt == data,
        }
        if rest_digest not in self.seen_rest:
            encoded["rest"] = rest
            self.seen_rest.add(rest_digest)
        if not encoded["byte_exact"]:
            encoded["verbatim"] = encode_bytes(data)
        if base is not None and shared == len(base_messages):
            self.heads = [h for h in self.heads if h[0] != base]
        self.heads = (self.heads + [(seq, serialised)])[-MAX_HEADS:]
        return encoded


def reconstruct(events):
    histories, rests, found = {}, {}, []
    for event in events:
        if event.get("event") != "request":
            continue
        seq = event["seq"]
        if event["kind"] == "raw":
            body = decode_bytes(event)
        else:
            prefix = histories.get(event["base"], [])[: event["prefix_len"]]
            if prefix_digest([dumps(m) for m in prefix]) != event["prefix_sha256"]:
                raise ValueError(f"request {seq}: prefix does not match")
            messages = prefix + event["messages"]
            histories[seq] = messages
            if "rest" in event:
                rests[event["rest_sha256"]] = event["rest"]
            rest = rests[event["rest_sha256"]]
            value = {
                k: messages if k == "messages" else rest[k] for k in event["keys"]
            }
            if event["byte_exact"]:
                body = dumps(value).encode("utf-8")
            else:
                body = decode_bytes(event["verbatim"])
                if json.loads(body) != value:
                    raise ValueError(f"request {seq}: stored messages differ")
        if sha256(body) != event["body_sha256"]:
            raise ValueError(f"request {seq}: body digest mismatch")
        found.append(Reconstructed(seq, body, event.get("byte_exact", True)))
    return found


def response_bodies(events):
    bodies = {}
    for event in events:
        if event.get("event") == "response_chunk":
            bodies[event["seq"]] = bodies.get(event["seq"], b"") + decode_bytes(event)
        elif event.get("event") == "response" and not event.get("chunked"):
            bodies[event["seq"]] = decode_bytes(event)
    return bodies
