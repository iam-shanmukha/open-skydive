"""Hands-free voice for the Linux client: always listening, and it keeps
listening while it works, so you can correct or add to a task as it runs.

    microphone -> EnergyVAD -> on-device speech-to-text (parakeet:v3 by default)
               -> WakeGate -> the Linux client (`client --stdin`, one session)

The client sends each request to the brain as spoken (input.text.append with
`spoken`): "stop" stops the task, anything else said while a task runs steers
it, and otherwise it starts a new task. Nothing is spoken back; what the agent
says arrives as desktop notifications.

Requests start with the wake word ("Jarvis, open the downloads folder"). While
a task runs, and for `follow_s` after a request or a task, no wake word is
needed. The microphone audio never leaves this computer: only the text of
accepted requests goes to the brain, which sends it with screenshots to the
planner model as for typed tasks.

Esc twice stops the task and ends listening; the toggle shortcut ends it too.
"""

from __future__ import annotations

import asyncio
import fcntl
import os
import random
import re
import shlex
import signal
import struct
import subprocess
import sys
import threading
import time
from dataclasses import dataclass, field
from pathlib import Path
from typing import TYPE_CHECKING, AsyncIterator, Callable

from .sources import mic_chunks, resample, wav_chunks
from .utterance import clean_transcript
from .vad import EnergyVAD

if TYPE_CHECKING:
    from .stt import STT

RATE = 16000
DEFAULT_WAKE = "jarvis"
# How speech-to-text tends to write "Jarvis".
_JARVIS = r"j[ae]r?v[iae]s"
_LEAD = r"^\W*(?:(?:hey|hi|ok|okay|yo)\W+)?"
FOLLOW_S = 8.0  # after a request or a task, more speech needs no wake word this long
READY_S = 30.0  # the client's session must be up by then
NOTIFY_ID = "openskydive-listen"


@dataclass
class WakeGate:
    """Which utterances are requests. Pure logic: the clock is passed in."""

    wake: str = DEFAULT_WAKE
    follow_s: float = FOLLOW_S
    always: bool = False  # no wake word at all
    open_until: float = 0.0
    active: set[str] = field(default_factory=set)  # ids of the client's active tasks

    def __post_init__(self) -> None:
        word = _JARVIS if self.wake.lower() == DEFAULT_WAKE else re.escape(self.wake.lower())
        self._re = re.compile(rf"{_LEAD}(?:{word})\b\W*", re.IGNORECASE)

    @property
    def busy(self) -> bool:
        return bool(self.active)

    def hear(self, text: str, now: float) -> str | None:
        """The request to send for this utterance, or None. The wake word
        alone ("Jarvis?") sends nothing but opens the follow-up window."""
        text = clean_transcript(text).strip()
        if not text:
            return None
        m = self._re.match(text)
        if m:
            self.open_until = now + self.follow_s
            rest = text[m.end() :].strip()
            return rest or None
        if self.always or self.busy or now < self.open_until:
            self.open_until = now + self.follow_s
            return text
        return None

    def task(self, task_id: str, state: str, now: float) -> None:
        """A `task <id> <state> <title>` line from the client."""
        if state == "active":
            self.active.add(task_id)
        else:
            self.active.discard(task_id)
            if not self.active:
                self.open_until = now + self.follow_s


def parse_client_line(line: str) -> tuple[str, ...]:
    """("task", id, state, title) | ("say", text) | ("error", text) | ("ready",) | ("other", line)."""
    line = line.rstrip("\n")
    if line == "ready":
        return ("ready",)
    if line.startswith("task "):
        parts = line.split(" ", 3)
        if len(parts) >= 3:
            return ("task", parts[1], parts[2], parts[3] if len(parts) > 3 else "")
    if line.startswith("say: "):
        return ("say", line[5:])
    if line.startswith("error"):
        return ("error", line)
    return ("other", line)


def log(line: str) -> None:
    """One line on stdout with the wall-clock time, for reading delays back."""
    now = time.time()
    print(f"{time.strftime('%H:%M:%S', time.localtime(now))}.{int(now % 1 * 1000):03d} {line}", flush=True)


def notify(title: str, body: str = "", *, replace: bool = True, urgency: str = "normal") -> None:
    argv = ["notify-send", "-a", "Open Skydive", "-u", urgency]
    if replace:
        argv += ["-h", f"string:x-canonical-private-synchronous:{NOTIFY_ID}"]
    try:  # fire and forget: a slow notification daemon must not stall listening
        subprocess.Popen([*argv, title, body], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    except OSError:
        pass
    log(f"{title}: {body}" if body else title)


def default_client() -> list[str]:
    env = os.environ.get("OPENSKYDIVE_CLIENT")
    if env:
        return shlex.split(env)
    appimage = Path.home() / "Applications" / "OpenSkydive.AppImage"
    return [str(appimage), "client"] if appimage.exists() else ["openskydive-linux"]


def client_argv(client: list[str], mode: str, brain: str | None) -> list[str]:
    argv = [*client, "--stdin", "--mode", mode, "--confirm", "ask"]
    if mode == "drive":
        argv.append("--yes-drive")  # starting the listener in Drive mode is the consent
    if brain:
        argv += ["--brain", brain]
    return argv


class ClientProcess:
    """The Linux client in `--stdin` mode; its stdout lines go to an asyncio queue."""

    def __init__(self, argv: list[str]):
        self.proc = subprocess.Popen(
            argv, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True, bufsize=1
        )
        self.lines: asyncio.Queue[str | None] = asyncio.Queue()
        loop = asyncio.get_running_loop()

        def pump() -> None:
            assert self.proc.stdout
            for line in self.proc.stdout:
                loop.call_soon_threadsafe(self.lines.put_nowait, line.rstrip("\n"))
            loop.call_soon_threadsafe(self.lines.put_nowait, None)

        threading.Thread(target=pump, daemon=True).start()

    def send(self, text: str) -> bool:
        try:
            assert self.proc.stdin
            self.proc.stdin.write(" ".join(text.split()) + "\n")
            self.proc.stdin.flush()
            return True
        except (OSError, ValueError):
            return False

    def close(self) -> None:
        try:
            if self.proc.stdin:
                self.proc.stdin.close()  # the client ends its session when stdin closes
        except OSError:
            pass
        try:
            self.proc.wait(timeout=5)
        except subprocess.TimeoutExpired:
            self.proc.terminate()
            try:
                self.proc.wait(timeout=3)
            except subprocess.TimeoutExpired:
                self.proc.kill()


async def utterances(source: AsyncIterator[tuple[bytes, int]], out: asyncio.Queue) -> None:
    """Cut the microphone stream into utterances (PCM16 at RATE) as you pause."""
    vad = EnergyVAD(rate=RATE, max_utterance_s=20.0)
    async for pcm, rate in source:
        if rate != RATE:
            pcm = resample(pcm, rate, RATE)
        for ev in vad.feed(pcm):
            if ev.kind == "end" and ev.pcm:
                out.put_nowait(ev.pcm)
    for ev in vad.flush():
        if ev.kind == "end" and ev.pcm:
            out.put_nowait(ev.pcm)
    out.put_nowait(None)


async def warm_up(stt: STT) -> None:
    """The first transcriptions of speech-length audio are several times slower."""
    noise = struct.pack(f"<{RATE * 4}h", *(random.randint(-3000, 3000) for _ in range(RATE * 4)))
    for _ in range(2):
        await stt.transcribe(noise, RATE)


@dataclass
class Listener:
    stt: STT
    client: ClientProcess
    gate: WakeGate
    say: Callable[..., None] = notify
    clock: Callable[[], float] = time.monotonic
    settle_s: float = 3.0  # after the microphone ends, for a sent request's task to start
    stopped: str = ""  # why it ended

    async def run(self, source: AsyncIterator[tuple[bytes, int]], stop: asyncio.Event) -> str:
        if not await self.wait_ready():
            return self.stopped
        wake = "" if self.gate.always else f'Say "{self.gate.wake.title()}, ..." to start. '
        self.say("Listening", f"{wake}Esc twice stops everything.")
        queue: asyncio.Queue = asyncio.Queue()
        mic = asyncio.create_task(utterances(source, queue))
        # Ends on: turned off, the client ended (Esc twice), or the
        # microphone ended and everything heard was transcribed.
        watched = [
            asyncio.create_task(self.transcribe(queue)),
            asyncio.create_task(self.follow_client()),
            asyncio.create_task(stop.wait()),
        ]
        await asyncio.wait(watched, return_when=asyncio.FIRST_COMPLETED)
        for j in [mic, *watched]:
            j.cancel()
        await asyncio.gather(mic, *watched, return_exceptions=True)
        if stop.is_set() and not self.stopped:
            self.stopped = "turned off"
        return self.stopped or "microphone closed"

    async def wait_ready(self) -> bool:
        try:
            async with asyncio.timeout(READY_S):
                while True:
                    line = await self.client.lines.get()
                    if line is None:
                        self.stopped = "the client could not start"
                        return False
                    log(line)
                    if line == "ready":
                        return True
        except TimeoutError:
            self.stopped = "the client did not connect to the brain"
            return False

    async def transcribe(self, queue: asyncio.Queue) -> None:
        await self.transcribe_all(queue)
        # The microphone ended (a test recording, or the device went away):
        # let the task in progress finish before the session closes.
        await asyncio.sleep(self.settle_s)
        while self.gate.busy:
            await asyncio.sleep(0.2)

    async def transcribe_all(self, queue: asyncio.Queue) -> None:
        while (pcm := await queue.get()) is not None:
            t0 = self.clock()
            try:
                text = await self.stt.transcribe(pcm, RATE)
            except Exception as exc:
                log(f"speech-to-text failed: {type(exc).__name__}: {exc}")
                continue
            ms = (self.clock() - t0) * 1000
            request = self.gate.hear(text, self.clock())
            log(f"heard ({ms:.0f} ms): {text!r} -> {'sent' if request else 'ignored'}")
            if request:
                self.say("Heard", request)
                if not self.client.send(request):
                    self.stopped = "the client closed"
                    return

    async def follow_client(self) -> None:
        while (line := await self.client.lines.get()) is not None:
            log(line)
            kind, *rest = parse_client_line(line)
            if kind == "task":
                task_id, state, title = rest
                self.gate.task(task_id, state, self.clock())
                if state in ("done", "stopped"):
                    self.say(f"Task {state}", title)
            elif kind == "say":
                self.say("Open Skydive", rest[0], replace=False)
            elif kind == "error":
                self.say("Open Skydive", rest[0], replace=False, urgency="critical")
            elif line.startswith("stopped: Esc"):
                self.stopped = "Esc pressed twice"
        if not self.stopped:
            self.stopped = "the client ended"


def lock_or_toggle(lock_path: Path, toggle: bool) -> object | None:
    """Hold the single-instance lock. Returns the open lock file, or None when
    another listener holds it (after asking it to stop, with toggle)."""
    lock_path.parent.mkdir(mode=0o700, exist_ok=True)
    f = open(lock_path, "a+")
    try:
        fcntl.flock(f, fcntl.LOCK_EX | fcntl.LOCK_NB)
    except BlockingIOError:
        f.seek(0)
        pid = f.read().strip()
        f.close()
        if toggle and pid.isdigit():
            try:
                os.kill(int(pid), signal.SIGTERM)
            except ProcessLookupError:
                pass
        return None
    f.seek(0)
    f.truncate()
    f.write(str(os.getpid()))
    f.flush()
    return f


async def main_async(args, config) -> int:
    from .stt import make_stt

    lock = lock_or_toggle(Path.home() / ".openskydive" / "listen.lock", args.toggle)
    if lock is None:
        print("another listener is running" + ("; asked it to stop" if args.toggle else ""), flush=True)
        return 0
    stt = make_stt(args.stt, config)
    notify("Open Skydive", "Loading speech recognition...")
    await warm_up(stt)
    client = ClientProcess(
        client_argv(shlex.split(args.client) if args.client else default_client(), args.mode, args.brain)
    )
    stop = asyncio.Event()
    loop = asyncio.get_running_loop()
    for sig in (signal.SIGTERM, signal.SIGINT):
        loop.add_signal_handler(sig, stop.set)
    gate = WakeGate(wake=args.wake, always=args.no_wake)
    try:
        source = wav_chunks(args.wav) if args.wav else mic_chunks(RATE)
        why = await Listener(stt, client, gate).run(source, stop)
    finally:
        client.close()
    notify("Stopped listening", why)
    return 0


def main(args, config) -> int:
    if sys.platform != "linux":
        print("openskydive listen drives the Linux client; on macOS and Windows use the app's voice", file=sys.stderr)
        return 2
    return asyncio.run(main_async(args, config))
