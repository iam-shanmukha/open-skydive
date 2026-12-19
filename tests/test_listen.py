"""Hands-free listener (audio/listen.py): no microphone, model or client process."""

import asyncio
import struct

from openskydive.audio.listen import Listener, WakeGate, client_argv, parse_client_line

LOUD = struct.pack("<480h", *([8000, -8000] * 240))  # 30 ms of "speech" at 16 kHz
QUIET = bytes(960)


def test_wake_word_starts_a_request_and_is_removed():
    g = WakeGate()
    assert g.hear("Jarvis, open the downloads folder.", 0) == "open the downloads folder."
    g = WakeGate()
    assert g.hear("Hey Jarvis open Firefox", 0) == "open Firefox"
    g = WakeGate()
    assert g.hear("Jervis, scroll down.", 0) == "scroll down."


def test_speech_without_the_wake_word_is_ignored_when_idle():
    g = WakeGate()
    assert g.hear("open the downloads folder", 0) is None
    assert g.hear("Jarvisson said hi", 0) is None, "the name must be a word of its own"
    assert g.hear("[BLANK_AUDIO]", 0) is None


def test_the_name_alone_opens_a_follow_up_window():
    g = WakeGate(follow_s=8)
    assert g.hear("Jarvis?", 0) is None
    assert g.hear("scroll down", 3) == "scroll down"
    assert g.hear("and again", 10) == "and again", "each request extends the window"
    assert g.hear("unrelated chatter", 30) is None


def test_everything_said_while_a_task_runs_goes_to_it():
    g = WakeGate(follow_s=8)
    assert g.hear("Jarvis, find flights to London", 0)
    g.task("1", "active", 1)
    assert g.hear("and sort them by price", 60) == "and sort them by price"
    assert g.hear("stop", 61) == "stop"
    g.task("1", "stopped", 62)
    assert g.hear("ok go back", 65) == "ok go back", "a follow-up right after the task"
    assert g.hear("talking to someone else", 90) is None


def test_custom_wake_word_and_no_wake_word():
    g = WakeGate(wake="Friday")
    assert g.hear("Friday, new tab", 0) == "new tab"
    assert g.hear("Jarvis, new tab", 100) is None
    assert WakeGate(always=True).hear("new tab", 0) == "new tab"


def test_client_lines_and_argv():
    assert parse_client_line("ready") == ("ready",)
    assert parse_client_line("task 3 active find flights to London") == (
        "task",
        "3",
        "active",
        "find flights to London",
    )
    assert parse_client_line("say: Opened it") == ("say", "Opened it")
    assert parse_client_line("error audio: nope")[0] == "error"
    assert client_argv(["c"], "drive", None) == ["c", "--stdin", "--mode", "drive", "--confirm", "ask", "--yes-drive"]
    assert "--yes-drive" not in client_argv(["c"], "guide", "ws://x")
    assert client_argv(["c"], "guide", "ws://x")[-2:] == ["--brain", "ws://x"]


class FakeSTT:
    def __init__(self, texts):
        self.texts = list(texts)

    async def transcribe(self, pcm, rate):
        return self.texts.pop(0)


class FakeClient:
    """Answers each request like the Linux client in --stdin mode."""

    def __init__(self, ready=True):
        self.lines: asyncio.Queue = asyncio.Queue()
        self.sent: list[str] = []
        self.lines.put_nowait("ready" if ready else None)

    def send(self, text):
        self.sent.append(text)
        n = len(self.sent)
        for line in (f"task {n} active {text}", f"say: on it: {text}", f"task {n} done {text}"):
            self.lines.put_nowait(line)
        return True


async def speech(n):
    """n utterances: 0.6 s of sound, then 0.7 s of silence each."""
    for _ in range(n):
        for chunk in [LOUD] * 20 + [QUIET] * 24:
            yield chunk, 16000
            await asyncio.sleep(0)


def run_listener(texts, client, utterances_n):
    said = []
    listener = Listener(FakeSTT(texts), client, WakeGate(), say=lambda *a, **kw: said.append(a), settle_s=0)

    async def go():
        return await listener.run(speech(utterances_n), asyncio.Event())

    return asyncio.run(go()), said


def test_listener_sends_requests_and_follow_ups_and_ignores_chatter():
    client = FakeClient()
    why, said = run_listener(["what's for lunch", "Jarvis, open the downloads folder", "and sort by date"], client, 3)
    assert client.sent == ["open the downloads folder", "and sort by date"]
    assert ("Open Skydive", "on it: open the downloads folder") in said
    assert why == "microphone closed"


def test_listener_ends_when_the_client_could_not_start():
    why, _ = run_listener([], FakeClient(ready=False), 0)
    assert why == "the client could not start"


def test_listener_ends_on_escape_twice():
    client = FakeClient()
    client.lines.put_nowait("stopped: Esc pressed twice")
    client.lines.put_nowait(None)

    async def forever():
        while True:
            yield QUIET, 16000
            await asyncio.sleep(0.01)

    listener = Listener(FakeSTT([]), client, WakeGate(), say=lambda *a, **kw: None)

    async def go():
        return await listener.run(forever(), asyncio.Event())

    assert asyncio.run(go()) == "Esc pressed twice"
