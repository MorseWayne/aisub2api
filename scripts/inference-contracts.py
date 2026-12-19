#!/usr/bin/env python3
"""Loopback inference contracts. Run after cargo build, with aiohttp, httpx,
openai and zstandard installed. Requires no login or existing proxy process.
"""
import asyncio
import io
import json
import os
from pathlib import Path
import socket
import sys
import tempfile
import time

from aiohttp import web
import httpx
from openai import AsyncOpenAI
import zstandard

ROOT = Path(__file__).resolve().parents[1]
BINARY = Path(sys.argv[1] if len(sys.argv) > 1 else ROOT / "target/debug/aisub2api").resolve()
CHAT = "chat/completions"
MESSAGES = "messages"
RESPONSES = "responses"
MODEL = "chatgpt/gpt-6-astra"
DIRECT = "openai/gpt-6-astra"
JSON_MODEL = "openai/gpt-5-codex"
SCHEMA = {"type": "object", "properties": {"v": {"type": "integer"}},
          "required": ["v"], "additionalProperties": False}
TOOL = {"name": "lookup", "parameters": SCHEMA, "strict": True}
CALL = dict(type="function_call", call_id="call_g", id="fc_g", name="lookup",
            arguments='{"v":1}', status="completed")
ITEM = dict(type="message", role="assistant", id="msg_real", phase="commentary",
            status="completed", content=[dict(type="output_text", text="SUB-TAIL",
            annotations=[dict(type="url_citation", title="source", url="https://example.org",
                              start_index=0, end_index=1)])])


def message(content, role="user"):
    return dict(role=role, content=content)


def events(response):
    return [json.loads(s[5:]) for s in response.text.splitlines()
            if s.startswith("data:") and s[5:].strip() != "[DONE]"]


def free_port():
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        return sock.getsockname()[1]


class Fixture:
    def __init__(self):
        self.calls = []
        self.override = None
        self.representations = []
        self.restricted = False
        self.case = ""
        self.entered = asyncio.Event()
        self.release = asyncio.Event()

    def begin(self, name, override=None):
        self.case = name
        self.override = override
        self.calls.clear()
        self.representations.clear()
        self.entered.clear()
        self.release.clear()

    def frames(self, body):
        if self.override is not None:
            yield from self.override
            return
        case = self.case
        base = dict(id="resp_" + str(len(self.calls)), model=body["model"], object="response")
        yield dict(type="response.created", response=dict(**base, status="in_progress", output=[]))
        output = [ITEM]
        if case == "ws":
            output = [dict(type="message", id=ITEM["id"], role="assistant", content=[dict(type="output_text", text="SUB-TAIL")])]
        if case in ("terminal-tool", "tool-cut", "conflict"):
            output = [CALL]
            if case == "tool-cut":
                output = [dict(CALL, arguments='{"v":', status="incomplete")]
            if case == "conflict":
                yield dict(type="response.output_item.added", output_index=0,
                           item=dict(CALL, arguments="", status="in_progress"))
                yield dict(type="response.function_call_arguments.delta", output_index=0,
                           item_id="fc_g", delta='{"v":0')
        elif case in ("indexed", "unindexed"):
            output = [dict(CALL, id="fc_"+v, call_id="call_"+v) for v in ("a", "b")]
            for i, tool in enumerate(output):
                event = dict(type="response.output_item.done", item=tool)
                if case == "indexed":
                    event["output_index"] = i
                yield event
        elif case == "refusal":
            output = [dict(ITEM, content=[dict(type="refusal", refusal="declined")])]
        else:
            if case != "item-only":
                yield dict(type="response.output_text.delta", item_id=ITEM["id"],
                           output_index=0, content_index=0, delta="SUB-")
                if case in ("done", "eof"):
                    if case == "done":
                        yield "[DONE]"
                    return
                yield dict(type="response.output_text.delta", item_id=ITEM["id"],
                           output_index=0, content_index=0, delta="TAIL")
            yield dict(type="response.output_item.done", output_index=0, item=output[0])
        result = dict(**base, status="completed", output=output,
                      usage=dict(input_tokens=20, output_tokens=7, total_tokens=27,
                                 input_tokens_details=dict(cached_tokens=12)))
        if case in ("unindexed", "indexed", "recover", "item-only"):
            del result["output"]
        if case in ("filter", "tool-cut"):
            result.update(status="incomplete", incomplete_details={
                "reason": "content_filter" if case == "filter" else "max_output_tokens"})
        yield dict(type="response."+result["status"], response=result)

    async def handler(self, request):
        path = request.path
        if path.endswith("/models"):
            if path.startswith("/sub/"):
                return web.json_response({"models": [dict(slug="gpt-6-astra",
                    support_verbosity=not self.restricted,
                    multi_agent_reasoning_effort="high" if self.restricted else "xhigh",
                    input_modalities=["text"] if self.restricted else ["text", "image"],
                    supported_reasoning_levels=[dict(effort=e) for e in
                                                (("low", "high", "ultra") if self.restricted else
                                                 ("high", "xhigh", "max", "ultra"))])]})
            return web.json_response({"object": "list", "data": [{"id": "gpt-4"}, {"id": "gpt-6-astra"}]})
        if request.headers.get("Upgrade", "").lower() == "websocket":
            ws = web.WebSocketResponse()
            await ws.prepare(request)
            async for frame in ws:
                body = json.loads(frame.data)
                self.calls.append(("ws", body, request.headers))
                if self.case == "abort-startup" and not self.entered.is_set():
                    self.entered.set()
                    try:
                        await asyncio.wait_for(ws.receive(), 4)
                    finally:
                        self.release.set()
                    return ws
                if self.case == "size":
                    await ws.close(code=1009)
                    return ws
                if self.case == "stale" and body.get("previous_response_id"):
                    await ws.send_json(dict(type="error", status=400, error=dict(
                        code="previous_response_not_found", message="Previous response not found")))
                    continue
                for event in self.frames(body):
                    await ws.send_json(event)
            return ws
        if request.method != "POST":
            return web.json_response({})
        data = await request.read()
        if request.headers.get("Content-Encoding") == "zstd":
            data = zstandard.ZstdDecompressor().stream_reader(io.BytesIO(data)).read()
        body = json.loads(data)
        self.calls.append((path, body, request.headers))
        if self.case == "redirect" and len(self.calls) == 1:
            return web.Response(status=307, headers={"Location": "/other" + path,
                                                      "x-should-retry": "false"})
        if self.case == "sse-ambiguous" and len(self.calls) == 1:
            err = dict(type="error", status=504, error=dict(code="server_error", message="timeout"))
            return web.Response(text=f"data: {json.dumps(err)}\\n\\n", content_type="text/event-stream")
        if self.case in ("denied", "no-replay", "ambiguous", "busy", "internal", "explicit") and len(self.calls) == 1:
            status = {"denied": 401, "busy": 503, "internal": 500, "explicit": 500}.get(self.case, 504)
            headers = {"x-should-retry": "false"} if self.case == "no-replay" else {}
            if self.case == "explicit":
                headers["x-should-retry"] = "true"
            return web.json_response({"error": {"message": "synthetic refusal"}},
                                     status=status, headers=headers)
        if self.override is not None and body.get("stream"):
            parts = []
            for evt in self.override:
                if isinstance(evt, str):
                    parts.append(f"data: {evt}\n\n")
                    continue
                prefix = f"event: {evt['type']}\n" if "type" in evt else ""
                parts.append(f"{prefix}data: {json.dumps(evt)}\n\n")
            return web.Response(text="".join(parts), content_type="text/event-stream")
        if self.case == "invalid":
            return web.Response(body=b"{invalid", content_type="application/json")
        if path.endswith("/messages"):
            return web.json_response(dict(id="m", type="message", role="assistant",
                content=[dict(type="text", text="ANTHROPIC")], stop_reason="end_turn",
                model=body["model"], usage=dict(input_tokens=2, output_tokens=1)))
        if path.endswith("/chat/completions"):
            answer = dict(role="assistant", content="KEY-TAIL")
            result = dict(id="chatcmpl_test", model=body["model"], created=1,
                          choices=[dict(index=0, message=answer, finish_reason="stop")])
            if not body.get("stream"):
                return web.json_response(dict(result, object="chat.completion"))
            result.update(object="chat.completion.chunk",
                          choices=[dict(index=0, delta=answer, finish_reason="stop")])
            return web.Response(text=f"data: {json.dumps(result)}\n\ndata: [DONE]\n\n",
                                content_type="text/event-stream")
        if (not body.get("stream") and self.case != "forced-sse") or (self.case == "terminal-tool" and path == "/key/responses"):
            self.representations.append("json")
            return web.json_response(list(self.frames(body))[-1]["response"])
        self.representations.append("sse")
        response = web.StreamResponse(headers={"Content-Type": "text/event-stream"})
        await response.prepare(request)
        try:
            for event in self.frames(body):
                raw = event if isinstance(event, str) else json.dumps(event)
                await response.write(f"data: {raw}\n\n".encode())
                if self.case == "join" and isinstance(event, dict) and event.get("delta") == "SUB-":
                    self.entered.set()
                    await asyncio.wait_for(self.release.wait(), 5)
            await response.write_eof()
        except ConnectionResetError:
            pass  # A consumer may end a rejected stream before reading the HTTP tail.
        return response


async def post(client, path, model=MODEL, stream=False, headers=None, **options):
    body = dict(model=model, stream=stream)
    if path == RESPONSES:
        body["input"] = "hello"
    else:
        body["messages"] = [message("hello")]
        if path == MESSAGES:
            body["max_tokens"] = 200
    body.update(options)
    return await client.post(path, json=body, headers=headers)


def text_of(reply):
    if reply.headers["content-type"].startswith("text/event-stream"):
        return "".join(e["choices"][0]["delta"].get("content") or ""
                       for e in events(reply) if e.get("choices"))
    return reply.json()["choices"][0]["message"]["content"]


async def isolation(client, f):
    for stream in (False, True):
        for second in (DIRECT, MODEL):
            f.begin("join")
            first = asyncio.create_task(post(client, CHAT, stream=stream))
            await asyncio.wait_for(f.entered.wait(), 3)
            other = asyncio.create_task(post(client, CHAT, second, stream))
            for _ in range(100):
                if len(f.calls) == 2:
                    break
                await asyncio.sleep(.01)
            f.release.set()
            a, b = await asyncio.gather(first, other)
            assert len(f.calls) == 2, "an independent generation was shared"
            assert text_of(a) == "SUB-TAIL"
            assert text_of(b) == ("KEY-TAIL" if second == DIRECT else "SUB-TAIL")
            assert f.calls[1][0] == ("/key/chat/completions" if second == DIRECT else "/sub/responses")
    f.begin("join")
    lead = asyncio.create_task(post(client, MESSAGES))
    await asyncio.wait_for(f.entered.wait(), 3)
    try:
        other = await asyncio.wait_for(post(client, MESSAGES, DIRECT), 2)
        assert len(f.calls) == 2 and other.json()["type"] == "message"
    finally:
        f.release.set()
        await lead


async def tools(client, f):
    for provider in (MODEL, JSON_MODEL):
        for path in (CHAT, MESSAGES):
            for stream in (True, False):
                f.begin("terminal-tool")
                tool = (dict(type="function", function=TOOL) if path == CHAT else
                        dict(name="lookup", input_schema=SCHEMA, strict=True))
                r = await post(client, path, provider, stream, tools=[tool])
                assert r.status_code == 200, (provider, path, stream, r.text)
                assert len(f.calls) == 1 and f.calls[0][1]["tools"][0]["strict"]
                assert f.calls[0][1]["stream"] is (stream or provider == MODEL)
                assert f.representations == ["sse" if provider == MODEL else "json"]
                assert "call_g" in r.text and "lookup" in r.text
                if stream:
                    chunks = events(r)
                    assert not any(e.get("error") for e in chunks)
                    if path == MESSAGES:
                        assert chunks[-1]["type"] == "message_stop"
                        assert sum(e["type"] == "message_stop" for e in chunks) == 1
                    else:
                        assert chunks[-1]["choices"][0]["finish_reason"] == "tool_calls"
                elif path == MESSAGES:
                    assert r.json()["content"][0]["input"] == {"v": 1}
                    assert r.json()["stop_reason"] == "tool_use"
                else:
                    choice = r.json()["choices"][0]
                    assert choice["finish_reason"] == "tool_calls"
                    assert choice["message"]["tool_calls"][0]["function"]["arguments"] == '{"v":1}'
    for case in ("indexed", "unindexed"):
        f.begin(case)
        r = await post(client, CHAT)
        assert [c["id"] for c in r.json()["choices"][0]["message"]["tool_calls"]] == [
            "call_a", "call_b"]
    for name in ("Bash", "undelegated_status"):
        f.begin("control")
        schema = dict(type="object", properties={k: {"type": "string"}
                      for k in ("command", "cwd")}, required=["command", "cwd"])
        choice = {"type": "function", "function": {"name": name}}
        r = await post(client, CHAT, tools=[dict(type="function", function=dict(
            name=name, strict=False, parameters=schema))], tool_choice=choice,
            messages=[message("first"), message("Never delegate.", "developer"), message("next")],
            reasoning_effort="ultra", verbosity="high",
            response_format=dict(type="json_schema", json_schema=dict(name="data", schema=SCHEMA,
                                                                      strict=True)))
        assert r.is_success, r.text
        body = f.calls[-1][1]
        assert body["tools"][0] == dict(type="function", name=name, parameters=schema, strict=False)
        assert body["tool_choice"] == dict(type="function", name=name)
        assert body["reasoning"]["effort"] == "xhigh" and body["text"]["verbosity"] == "high"
        assert body["text"]["format"]["schema"] == SCHEMA
        assert body["input"][1]["role"] == "developer" and "Proactive" not in str(body)
    f.begin("schema")
    await post(client, MESSAGES, output_config=dict(format=dict(type="json_schema", schema=SCHEMA)))
    assert f.calls[0][1]["text"]["format"]["schema"] == SCHEMA


async def lifecycle(client, f):
    for case in ("done", "eof", "conflict"):
        f.begin(case)
        for stream in (True, False):
            r = await post(client, CHAT, stream=stream)
            if stream:
                assert any("error" in e for e in events(r)), r.text
                assert '"finish_reason":"stop"' not in r.text
            else:
                assert r.status_code == 502, r.text
    for model in (DIRECT, JSON_MODEL):
        f.begin("invalid")
        assert (await post(client, CHAT, model)).status_code == 502
    for case, reason in (("filter", "content_filter"), ("tool-cut", "length")):
        f.begin(case)
        r = await post(client, CHAT)
        assert r.json()["choices"][0]["finish_reason"] == reason
    f.begin("refusal")
    assert (await post(client, CHAT)).json()["choices"][0]["message"]["refusal"] == "declined"
    f.begin("item-only")
    assert (await post(client, MESSAGES)).json()["content"][0]["text"] == "SUB-TAIL"
    for stream in (False, True):
        assert text_of(await post(client, CHAT, stream=stream)) == "SUB-TAIL"
    for stream in (False, True):
        f.begin("recover")
        r = await post(client, RESPONSES, stream=stream)
        result = events(r)[-1]["response"] if stream else r.json()
        assert result["output"] == [ITEM]
        assert f.calls[0][1]["stream"] is True
    f.begin("done")
    result = events(await post(client, RESPONSES, stream=True))
    assert [r["type"] for r in result].count("response.created") == 1
    assert result[-1]["type"] == "error"


async def requests(client, f):
    f.begin("long")
    result = "a" * 100000 + "-MIDDLE-TEXT-" + "b" * 100000
    history = [message(str(i) + "z" * 80000, "assistant" if i % 2 else "user")
               for i in range(16)]
    r = await post(client, CHAT, messages=history + [
        dict(role="assistant", content=None, tool_calls=[dict(
            id="c", type="function", function=dict(name="lookup", arguments="{}"))]),
        dict(role="tool", tool_call_id="c", content=result)])
    assert r.is_success, r.text
    items = f.calls[-1][1]["input"]
    assert items[-1]["output"] == result and items[:16] == history
    f.begin("metadata")
    key, lite = "x-codex-turn-metadata", "x-openai-internal-codex-responses-lite"
    r = await post(client, RESPONSES, client_metadata={key: "x"*3000},
                   headers={key: '{"id":"small"}', lite: "true"}, parallel_tool_calls=True)
    assert r.is_success, r.text
    headers = f.calls[-1][2]
    assert headers.getall(key) == ['{"id":"small"}'] and lite not in headers
    f.begin("large-tools")
    await post(client, RESPONSES, tools=[dict(type="function", name="huge",
               parameters=SCHEMA, description="a"*280000)])
    assert len(f.calls[0][1]["tools"][0]["description"]) == 280000
    f.begin("opposite")
    r = await post(client, CHAT, model="anthropic/claude-test", max_completion_tokens=42)
    assert text_of(r) == "ANTHROPIC" and f.calls[0][1]["max_tokens"] == 42
    f.begin("native-messages")
    blocks = [dict(type="text", text="preserve whitespace  ", cache_control={"type": "ephemeral",
              "ttl": "1h"}, future_field={"opaque": 1})]
    r = await post(client, MESSAGES, model="anthropic/claude-test", messages=[message(blocks)])
    assert r.is_success and f.calls[0][1]["messages"][0]["content"] == blocks

    f.begin("reject-invalid-schema")
    r = await post(client, MESSAGES, tools=[dict(name="lookup", input_schema={
        "type": "object", "properties": {"x": {"type": "string"}}, "required": "x"})])
    assert r.status_code == 400 and not f.calls

    f.begin("known-limit")
    r = await post(client, MESSAGES)
    assert r.headers["x-aisub2api-output-limit"] == "not-enforced"

    f.begin("input-image")
    r = await post(client, CHAT, messages=[message([dict(type="image_url", image_url={
        "url": "https://example.invalid/fixture.png", "detail": "high"})])])
    assert r.is_success and f.calls[0][1]["input"][0]["content"][0]["detail"] == "high"

    f.begin("strict-false")
    r = await post(client, CHAT, response_format={"type": "json_object"}, tools=[
        dict(type="function", function={"name": "example", "parameters": SCHEMA})])
    assert r.is_success and f.calls[0][1]["tools"][0]["strict"] is False
    assert f.calls[0][1]["text"]["format"]["type"] == "json_object"

    f.begin("sdk")
    async with AsyncOpenAI(api_key="local", base_url=str(client.base_url), max_retries=0,
                           http_client=httpx.AsyncClient(trust_env=False)) as api:
        response = await api.responses.create(model=MODEL, input="hello")
        assert response.output_text == "SUB-TAIL"
        answer = await api.chat.completions.create(model=MODEL, messages=[message("hello")])
        assert answer.choices[0].message.content == "SUB-TAIL"
        assert answer.usage.total_tokens == 27


async def continuation(client, f, trusted):
    for previous in ("SUB-TAIL", "CHANGED", None):
        f.begin("ws")
        turn = [message("first-" + str(previous))]
        meta = {"session_id": "thread-" + str(previous)}
        await post(client, CHAT, messages=turn, metadata=meta)
        if previous is not None:
            turn.append(message(previous, "assistant"))
        turn.append(message("next"))
        r = await post(client, CHAT, messages=turn, metadata=meta)
        assert r.is_success and [x[0] for x in f.calls] == ["ws", "ws"]
        sent = f.calls[-1][1]
        if trusted and previous == "SUB-TAIL":
            assert sent["previous_response_id"] == "resp_1" and sent["input"] == turn[-1:]
        else:
            assert "previous_response_id" not in sent and sent["input"] == turn


def complete(output, rid="r"):
    return dict(type="response.completed", response=dict(id=rid, status="completed", output=output))


async def inconsistent_output(client, f):
    start = dict(type="response.created", response=dict(id="r", status="in_progress"))
    final = dict(type="response.output_item.done", item=CALL, output_index=0)
    changed = dict(CALL, arguments='{"v":2}')
    args = dict(type="response.function_call_arguments.done", arguments=CALL["arguments"],
                output_index=0, item_id=CALL["id"])
    for wire in (
        [complete([dict(CALL, status="incomplete")])],
        [complete([dict(ITEM, status="incomplete")])],
        [dict(type="response.completed", response={"id":"r", "status":"completed"})],
        [complete([dict(type="message", role="assistant", status="completed")])],
        [complete([dict(CALL, arguments='{"v":')])],
        [complete([dict(CALL, call_id=None)])],
        [complete([CALL, dict(CALL, id="different")])],
        [final, complete([changed])],
        [args, complete([changed])],
        [final, complete([dict(CALL, call_id="other")])],
        [final, complete([dict(CALL, name="other")])],
        [complete([ITEM], "other")],
        [dict(type="response.completed", response={})],
    ):
        for path in (CHAT, MESSAGES, RESPONSES):
            for stream in (False, True):
                f.begin("invalid-final", [start, *wire])
                r = await post(client, path, stream=stream)
                assert len(f.calls) == 1
                if stream:
                    data = events(r)
                    assert sum(bool(e.get("error")) or e.get("type") == "error" for e in data) == 1, r.text
                    assert not any(e.get("type") in ("message_stop", "response.completed")
                                   or any(c.get("finish_reason") for c in e.get("choices", ()))
                                   for e in data), r.text
                else:
                    assert r.status_code == 502, r.text
    for stream in (False, True):
        parts = [dict(type="message", id=k, role="assistant",
                      content=[dict(type="output_text", text=k)]) for k in ("B", "A")]
        deltas = [dict(type="response.output_text.delta", output_index=i, content_index=0,
                       item_id=parts[i]["id"], delta=parts[i]["id"]) for i in (1, 0)]
        f.begin("ordered", [start, *deltas, complete(parts)])
        assert text_of(await post(client, CHAT, stream=stream)) == "BA"
        f.begin("summary", [start, complete([dict(type="reasoning", id="rs",
                summary=[dict(type="summary_text", text="summary-only")])])])
        r = await post(client, CHAT, stream=stream)
        assert r.text.count("summary-only") == 1, r.text
        f.begin("recover-text", [start, deltas[1], complete([])])
        r = await post(client, RESPONSES, stream=stream)
        doc = events(r)[-1]["response"] if stream else r.json()
        assert doc["output"][0]["content"][0]["text"] == "B"
    f.begin("bare-error", [start, dict(type="error", message="later", code="rate_limit_exceeded")])
    r = await post(client, RESPONSES)
    assert r.status_code == 429 and r.json()["error"]["code"] == "rate_limit_exceeded"


async def stream_order(client, f):
    start = dict(type="message_start", message=dict(id="m", role="assistant", content=[]))
    delta = dict(type="message_delta", delta=dict(stop_reason="end_turn"))
    stop = dict(type="message_stop")
    block = dict(type="content_block_start", index=0, content_block=dict(type="text", text=""))
    for wire in ([stop], [start, delta], [start, block, delta, stop],
                 [start, delta, dict(type="error", error=dict(type="api_error", message="late"))]):
        for path in (CHAT, MESSAGES):
            f.begin("bad-messages", wire)
            r = await post(client, path, "anthropic/claude-test", True)
            assert len(f.calls) == 1 and sum("error" in e for e in events(r)) == 1
            assert not any(e.get("type") in ("message_stop", "message_delta")
                           or any(c.get("finish_reason") for c in e.get("choices", ()))
                           for e in events(r)), (wire, r.text)

    def chunk(reason=None, **fields):
        return dict(id="c", model="gpt-4", object="chat.completion.chunk",
                    choices=[dict(index=0, delta=fields, finish_reason=reason)])

    def call(i, args, **meta):
        return dict(index=i, function=dict(arguments=args, **({"name": "lookup"} if meta else {})),
                    **meta)

    wire = [chunk(tool_calls=[call(i, '{"v":') for i in range(2)]),
            chunk(tool_calls=[call(i, str(i)+'}', id=f"call_{i}") for i in (1, 0)]),
            chunk("tool_calls"), "[DONE]"]
    f.begin("late-id", wire)
    data = events(await post(client, MESSAGES, "openai/gpt-4", True))
    assert [e["type"] for e in data] == (["message_start"] +
            ["content_block_start", "content_block_delta", "content_block_stop"] * 2 +
            ["message_delta", "message_stop"]), data
    for i in (0, 1):
        assert data[1+3*i]["content_block"]["id"] == f"call_{i}"
        assert json.loads(data[2+3*i]["delta"]["partial_json"]) == {"v": i}
    f.begin("large-indices", [chunk(tool_calls=[call(i, '{"v":1}', id=f"call_{i}")
                                                for i in (0, 2**32)]),
                              chunk("tool_calls"), "[DONE]"])
    data = events(await post(client, MESSAGES, "openai/gpt-4", True))
    assert [e["content_block"]["id"] for e in data if e["type"] == "content_block_start"] == [
        "call_0", "call_4294967296"], data
    assert [json.loads(e["delta"]["partial_json"]) for e in data
            if e.get("delta", {}).get("type") == "input_json_delta"] == [{"v":1}]*2
    f.begin("no-usage", [chunk(content="x") for _ in range(20)] + [chunk("stop"), "[DONE]"])
    r = await post(client, CHAT, "openai/gpt-4", True, stream_options={"include_usage": True})
    assert text_of(r) == "x" * 20 and all(not e.get("usage") for e in events(r)), r.text


async def lanes(client, f, lane):
    enabled = lane != "off"
    model = "chatgpt/gpt-6-luna" if lane == "auto" else MODEL
    for stream in (False, True):
        for content in ("question", [message("question")]):
            for tools_option in (None, [], [dict(TOOL, type="function")]):
                f.begin("lane")
                options = {} if tools_option is None else {"tools": tools_option}
                if tools_option:
                    options["tool_choice"] = {"type": "function", "name": "lookup"}
                r = await post(client, RESPONSES, model, stream, input=content,
                               instructions="required-sentinel", **options)
                assert r.is_success and len(f.calls) == 1, r.text
                _, body, headers = f.calls[0]
                assert body["input"][-1] == message("question")
                assert json.dumps(body).count("required-sentinel") == 1
                assert ("x-openai-internal-codex-responses-lite" in headers) == enabled
                if enabled:
                    assert body["input"][0]["type"] == "additional_tools"
                    assert "tools" not in body and body["parallel_tool_calls"] is False
                if tools_option:
                    declared = body["input"][0]["tools"][0]["tools"] if enabled else body["tools"]
                    assert declared == tools_option and body["tool_choice"] == options["tool_choice"]
    print("PASS Lite", lane)


async def budget(client, f, single):
    for model in ("openai/gpt-4", "anthropic/claude-test", MODEL):
        f.begin("redirect")
        r = await post(client, CHAT, model)
        assert not r.is_success and len(f.calls) == 1, (model, len(f.calls), r.status_code)
        for case in ("no-replay", "ambiguous", "busy", "internal", "explicit"):
            f.begin(case)
            r = await post(client, CHAT, model)
            replay = case in ("busy", "explicit") and not single
            assert len(f.calls) == (2 if replay else 1) and r.is_success == replay, (model, case, r.text)
    f.begin("sse-ambiguous")
    r = await post(client, CHAT)
    assert not r.is_success and len(f.calls) == 1, r.text
    if single:
        for path in (CHAT, MESSAGES, RESPONSES):
            f.begin("denied")
            assert (await post(client, path)).status_code == 401 and len(f.calls) == 1
            f.begin("authorized")
            assert (await post(client, path)).is_success and len(f.calls) == 1
    print("PASS shared budget, single =", single)


async def projection_contract(client, f):
    for path in (CHAT, MESSAGES):
        f.begin("forced-sse")
        r = await post(client, path, JSON_MODEL)
        assert r.is_success and "SUB-TAIL" in r.text, r.text
    calls = [dict(CALL, id="fc_"+i, call_id="call_"+i) for i in ("a","b")]
    wire = [dict(type="response.output_item.done", item=calls[i], output_index=i)
            for i in (1,0)] + [complete(calls)]
    for path in (CHAT, MESSAGES):
        for stream in (False, True):
            f.begin("reverse-tools", wire)
            r = await post(client, path, stream=stream)
            assert r.is_success and 0 <= r.text.index("call_a") < r.text.index("call_b"), r.text
    for stream in (False, True):
        f.begin("summary-tail", [
            dict(type="response.reasoning_summary_text.delta", item_id="rs", output_index=0,
                 summary_index=0, delta="VIEW"),
            complete([dict(type="reasoning", id="rs",
                           summary=[dict(type="summary_text", text="VIEW-MORE")])])])
        r = await post(client, MESSAGES, stream=stream)
        text = ("".join(e.get("delta",{}).get("thinking","") for e in events(r))
                if stream else r.json()["content"][0]["thinking"])
        assert text == "VIEW-MORE", r.text


async def rotate_grant(client, f, root):
    f.begin("join")
    held = asyncio.create_task(post(client, CHAT))
    await asyncio.wait_for(f.entered.wait(), 4)
    token = root / "chatgpt/token.json"
    host = f"http://127.0.0.1:{client.base_url.port}"
    try:
        record = json.loads(token.read_text())
        record.update(account_id="replacement", access_token="replacement", refresh_token="new")
        token.write_text(json.dumps(record))
        (await client.post(host + "/admin/restart")).raise_for_status()
        f.case = "after-switch"
        assert (await post(client, CHAT)).is_success
        assert [headers["Authorization"] for _,_,headers in f.calls] == [
            "Bearer synthetic","Bearer replacement"]
    finally:
        f.release.set()
        await held
    token.unlink()
    (await client.post(host + "/admin/restart")).raise_for_status()
    f.begin("after-removal")
    assert not (await post(client, CHAT)).is_success and not f.calls


async def startup_cancel(client, f):
    f.begin("abort-startup")
    meta = {"session_id": "interrupted"}
    _, writer = await asyncio.open_connection("127.0.0.1", client.base_url.port)
    body = json.dumps(dict(model=MODEL,messages=[message("cancel")],metadata=meta)).encode()
    writer.write(("POST /v1/chat/completions HTTP/1.1\r\nHost: 127.0.0.1\r\n"
                  "Authorization: Bearer local\r\nContent-Type: application/json\r\n"
                  f"Content-Length: {len(body)}\r\n\r\n").encode() + body)
    await writer.drain()
    await asyncio.wait_for(f.entered.wait(), 4)
    writer.close()
    await writer.wait_closed()
    await asyncio.wait_for(f.release.wait(), 5)
    f.begin("ws")
    turn=[message("new")]
    assert (await post(client, CHAT, messages=turn, metadata=meta)).is_success
    turn += [message("SUB-TAIL","assistant"),message("next")]
    assert (await post(client, CHAT, messages=turn, metadata=meta)).is_success
    assert f.calls[-1][1].get("previous_response_id") == "resp_1"


async def restricted(client, f):
    f.begin("effective-effort")
    r = await post(client, MESSAGES, metadata={"intent":"deep_think"})
    assert r.is_success and f.calls[0][1]["reasoning"]["effort"] == "high"
    for path in (CHAT, MESSAGES, RESPONSES):
        f.begin("fragmented", [dict(type="response.output_text.delta", output_index=0,
            item_id="m", delta="A") for _ in range(40)] + [complete([dict(
                type="message", id="m", content=[dict(type="output_text", text="A"*40)])])])
        r = await post(client, path)
        assert r.is_success and "A"*40 in r.text, r.text

    directory = {m["qualified_id"]: m for m in (await client.get("models")).json()["data"]}
    for model, supported in (("gateway/gpt-6-astra", False), ("openai/gpt-4", True)):
        f.begin("catalog")
        assert ("/responses" in directory[model]["supported_endpoints"]) == supported
        assert (await post(client, RESPONSES, model)).is_success == supported
        assert bool(f.calls) == supported
    for path in (CHAT, MESSAGES, RESPONSES):
        native = path == RESPONSES
        image = {CHAT: dict(type="image_url", image_url={"url":"https://example.invalid/1"}),
                 MESSAGES: dict(type="image", source=dict(type="url", url="https://example.invalid/1")),
                 RESPONSES: dict(type="input_image", image_url="https://example.invalid/1")}[path]
        for opts in ({"reasoning": {"effort":"max"}} if native else {"reasoning_effort":"max"},
                     {"input" if native else "messages": [message([image])]}):
            f.begin("restricted")
            r = await post(client, path, **opts)
            assert r.status_code == 400 and not f.calls, r.text
    f.begin("unrepresentable")
    for opts in ({"tools":[dict(name="web_search", type="web_search_20250305")]},
                 {"messages":[message([dict(type="document", source={"type":"text","data":"doc"})])]},
                 {"messages":[message([dict(type="tool_result", tool_use_id="id", content=[
                     {"type":"image", "source":{"type":"url", "url":"https://example.invalid/1"}}])])]}):
        assert (await post(client, MESSAGES, "openai/gpt-4", **opts)).status_code == 400 and not f.calls
    f.begin("tools-serial")
    r = await post(client, MESSAGES, "openai/gpt-4", tools=[dict(name="lookup", input_schema=SCHEMA)],
                   tool_choice={"type":"auto", "disable_parallel_tool_use":True})
    assert r.is_success and f.calls[0][1]["parallel_tool_calls"] is False


async def failed_continuation(client, f):
    turn = [message("previous")]
    followup = turn + [message("SUB-TAIL", "assistant"), message("next")]
    for case in ("conflict", "changed-id", "unknown-attribute", "stale"):
        meta = {"session_id": case}
        item = dict(type="message", role="assistant", id="m",
                    content=[dict(type="output_text", text="SUB-TAIL")])
        if case == "unknown-attribute":
            item["future"] = "retained"
        f.begin("first", [dict(type="response.created", response={"id":"first"}),
                         dict(type="response.output_text.delta", item_id="m", output_index=0,
                              delta="wrong" if case == "conflict" else "SUB-TAIL"),
                         complete([item], "wrong" if case == "changed-id" else "first")])
        r = await post(client, CHAT, messages=turn, metadata=meta)
        assert r.status_code == (502 if case in ("conflict", "changed-id") else 200), r.text
        f.begin(case if case == "stale" else "ws")
        r = await post(client, CHAT, messages=followup, metadata=meta)
        assert len(f.calls) == 1 and f.calls[0][0] == "ws", f.calls
        if case == "stale":
            assert not r.is_success and f.calls[0][1]["previous_response_id"] == "first"
        else:
            assert r.is_success and "previous_response_id" not in f.calls[0][1]
    f.begin("size")
    assert not (await post(client, CHAT)).is_success and len(f.calls) == 1


async def cancellation_reload(client, f, config):
    host = f"http://127.0.0.1:{client.base_url.port}"

    async def wait_for(predicate):
        for _ in range(300):
            data = (await client.get(host + "/admin/metrics")).json()
            if predicate(data):
                return data
            await asyncio.sleep(.01)
        raise AssertionError(("missing settlement", data["requests_total"], data.get("models")))

    for count, stream in enumerate((False, True), 1):
        f.begin("join")
        reader, writer = await asyncio.open_connection("127.0.0.1", client.base_url.port)
        body = json.dumps(dict(model=MODEL, messages=[message("cancel")], stream=stream)).encode()
        writer.write(("POST /v1/chat/completions HTTP/1.1\r\nHost: 127.0.0.1\r\n"
                      "Authorization: Bearer local\r\nContent-Type: application/json\r\n"
                      f"Content-Length: {len(body)}\r\n\r\n").encode() + body)
        await writer.drain()
        await asyncio.wait_for(f.entered.wait(), 4)
        if stream:
            await asyncio.wait_for(reader.read(1024), 4)
        writer.close()
        await writer.wait_closed()
        try:
            data = await wait_for(lambda d: len(d["observability"]["recent"]) == count)
            assert data["requests_total"] == data["models"]["gpt-6-astra"]["requests"] == count
            assert all(e["terminal_reason"] == "client_disconnected" and e["upstream_attempts"] == 1
                       for e in data["observability"]["recent"]), data["observability"]["recent"]
        finally:
            f.release.set()
        # The upstream is independent of the handler once the client has gone.
        await asyncio.sleep(.05)
    f.begin("busy")
    assert (await post(client, CHAT)).is_success
    data = await wait_for(lambda d: len(d["observability"]["recent"]) == 3)
    assert data["models"]["gpt-6-astra"]["requests"] == 3
    assert sorted(e["upstream_attempts"] for e in data["observability"]["recent"]) == [1, 1, 2]

    f.begin("join")
    held = asyncio.create_task(post(client, CHAT, model="default"))
    await asyncio.wait_for(f.entered.wait(), 4)
    queued = asyncio.create_task(post(client, CHAT, model="default"))
    try:
        await wait_for(lambda d: d["requests_total"] == 5)
        assert len(f.calls) == 1
        original = config.read_text()
        updated = original.replace(f'default = "{MODEL}"', f'default = "{DIRECT}"')
        assert original != updated
        config.write_text(updated)
        (await client.post(host + "/admin/restart")).raise_for_status()
    finally:
        f.release.set()
    first, second = await asyncio.gather(held, queued)
    assert first.is_success and second.status_code == 503 and len(f.calls) == 1
    f.begin("after-reload")
    assert text_of(await post(client, CHAT, model="default")) == "KEY-TAIL"


async def run(fixture, upstream, mode, trusted=False, *, lane="off", single=False, narrow=False,
              accounting=False):
    with tempfile.TemporaryDirectory() as home:
        root = Path(home, ".config", "aisub2api")
        (root / "chatgpt").mkdir(parents=True)
        (root / "chatgpt/token.json").write_text(json.dumps(dict(
            access_token="synthetic", refresh_token="fake", account_id="fixture",
            expires_at=int(time.time()) + 7200)))
        port = free_port()
        fixture.restricted = narrow
        attempts = 1 if single else 3
        (root / "config.toml").write_text(f"""
[providers.gateway]
api_key = "fake"
base_url = "{upstream}/gateway"
[providers.openai]
runtime.retry.max_attempts = {attempts}
api_key = "fake"
base_url = "{upstream}/key"
[providers.anthropic]
runtime.retry.max_attempts = {attempts}
api_key = "fake"
base_url = "{upstream}/anthropic"
[providers.chatgpt]
runtime.retry.max_attempts = {attempts}
base_url = "{upstream}/sub"
[providers.chatgpt.chatgpt]
transport = "{mode}"
responses_lite = "{lane}"
trusted_session_continuation = {str(trusted).lower()}
[model]
default = "{MODEL}"
[server]
host = "127.0.0.1"
auth_token = "local"
port = {port}
[limits]
max_non_stream_response_bytes = {2048 if narrow else 33554432}
max_concurrency = {1 if accounting else 16}
provider_max_concurrency = {1 if accounting else 16}
[observability]
enabled = {str(accounting).lower()}
""")
        env = dict(HOME=home, XDG_CONFIG_HOME=str(root.parent), XDG_CACHE_HOME=home+"/.cache",
                   PATH=os.defpath, NO_PROXY="127.0.0.1", HTTPS_PROXY="http://127.0.0.1:1")
        process = await asyncio.create_subprocess_exec(
            BINARY, "server", "start", cwd=home, env=env, stdout=asyncio.subprocess.DEVNULL,
            stderr=asyncio.subprocess.DEVNULL)
        try:
            async with httpx.AsyncClient(base_url=f"http://127.0.0.1:{port}/v1/",
                                         headers={"Authorization": "Bearer local"},
                                         trust_env=False, timeout=6) as client:
                for _ in range(100):
                    try:
                        (await client.get("models")).raise_for_status()
                        break
                    except httpx.ConnectError:
                        await asyncio.sleep(.05)
                else:
                    raise RuntimeError("isolated proxy did not start")
                if accounting:
                    await cancellation_reload(client, fixture, root / "config.toml")
                    print("PASS cancellation, attempt accounting, queued reload")
                elif narrow:
                    await restricted(client, fixture)
                    await stream_order(client, fixture)
                    print("PASS restricted catalog and small buffer")
                elif mode == "sse":
                    await lanes(client, fixture, lane)
                    if lane == "on":
                        await budget(client, fixture, True)
                    if lane != "off":
                        return
                    await budget(client, fixture, False)
                    for check in (isolation, tools, lifecycle, requests, inconsistent_output, stream_order, projection_contract):
                        await check(client, fixture)
                        print("PASS", check.__name__)
                    await rotate_grant(client, fixture, root)
                    print("PASS grant rotation")
                else:
                    if single:
                        await startup_cancel(client, fixture)
                        print("PASS startup cancellation")
                        await failed_continuation(client, fixture)
                        print("PASS rejected continuation")
                        return
                    await continuation(client, fixture, trusted)
                    print("PASS continuation, trusted =", trusted)
        finally:
            if process.returncode is None:
                process.terminate()
                try:
                    await asyncio.wait_for(process.wait(), 3)
                except asyncio.TimeoutError:
                    process.kill()
                    await process.wait()


async def retired_provider():
    with tempfile.TemporaryDirectory() as home:
        root = Path(home, ".config", "aisub2api")
        root.mkdir(parents=True)
        config = root / "config.toml"
        grant = root / "copilot" / "github_token"
        grant.parent.mkdir()
        grant.write_text("unused-synthetic-grant")
        env = dict(HOME=home, XDG_CONFIG_HOME=str(root.parent), PATH=os.defpath,
                   XDG_CACHE_HOME=home+"/.cache", HTTPS_PROXY="http://127.0.0.1:1")

        async def rejected(*args):
            proc = await asyncio.create_subprocess_exec(
                BINARY, *args, cwd=home, env=env, stdin=asyncio.subprocess.DEVNULL,
                stdout=asyncio.subprocess.PIPE, stderr=asyncio.subprocess.PIPE)
            try:
                out, err = await asyncio.wait_for(proc.communicate(), 5)
            finally:
                if proc.returncode is None:
                    proc.kill()
                    await proc.wait()
            assert proc.returncode != 0 and b"offline" in out+err, (args, proc.returncode)

        await rejected("provider","add","copilot")
        await rejected("provider","add","github-copilot")
        assert not config.exists()
        for sample in ["[providers.copilot]", "[providers.old]\nprovider_type='github-copilot'",
                       "[providers.old.copilot]\noauth_app='vscode'", "[model]\ndefault='copilot/m'"]:
            config.write_text(sample)
            for args in [("config","validate"),("provider","list"),("tui",)]:
                await rejected(*args)
                assert config.read_text() == sample
            assert grant.read_text()=="unused-synthetic-grant"
        print("PASS retired provider migration")


async def main():
    await retired_provider()
    fixture = Fixture()
    app = web.Application(client_max_size=20*1024*1024)
    app.router.add_route("*", "/{provider}/{tail:.*}", fixture.handler)
    runner = web.AppRunner(app, auto_decompress=False)
    await runner.setup()
    port = free_port()
    await web.TCPSite(runner, "127.0.0.1", port).start()
    try:
        for mode, trusted in [("sse", False), ("auto", False), ("auto", True)]:
            await run(fixture, f"http://127.0.0.1:{port}", mode, trusted)
        for opts in (dict(lane="on", single=True), dict(lane="auto"), dict(narrow=True), dict(accounting=True)):
            await run(fixture, f"http://127.0.0.1:{port}", "sse", **opts)
        await run(fixture, f"http://127.0.0.1:{port}", "auto", True, single=True)
    finally:
        await runner.cleanup()


if __name__ == "__main__":
    if not __debug__:
        raise SystemExit("run without -O so protocol assertions stay enabled")
    asyncio.run(asyncio.wait_for(main(), 90))
