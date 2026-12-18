import asyncio
import json
import sys

from openskydive.cli import _key_vendor, selected_key_report, serve_notes
from openskydive.config import Config
from openskydive.providers import claude_code as cc
from openskydive.providers import get_provider
from openskydive.types import Frame, Message


def test_child_env_drops_api_keys():
    env = cc.child_env({"PATH": "/bin", "HOME": "/h", "ANTHROPIC_API_KEY": "sk-x", "OPENAI_API_KEY": "k", "FOO": "1"})
    assert env["PATH"] == "/bin" and "ANTHROPIC_API_KEY" not in env and "OPENAI_API_KEY" not in env and "FOO" not in env


def test_argv_is_locked_down():
    argv = cc.build_argv("/x/claude", "sonnet", "sys")
    assert argv[:2] == ["/x/claude", "-p"]
    assert "--tools" in argv and argv[argv.index("--tools") + 1] == ""
    assert "--strict-mcp-config" in argv and "--no-session-persistence" in argv
    assert argv[argv.index("--model") + 1] == "sonnet"


def test_user_message_has_image_block():
    f = Frame(jpeg=b"\xff\xd8abc", width=10, height=10, t=0.0)
    msg = json.loads(cc.user_message_line("hi", [f]))
    kinds = [b["type"] for b in msg["message"]["content"]]
    assert kinds == ["text", "image"]


def test_delta_text():
    ev = {
        "type": "stream_event",
        "event": {"type": "content_block_delta", "delta": {"type": "text_delta", "text": "click 1 2\n"}},
    }
    assert cc.delta_text(ev) == "click 1 2\n"
    assert cc.delta_text({"type": "assistant"}) == ""


def test_vendor_resolves():
    p = get_provider("claudecode:sonnet")
    assert p.name == "claudecode:sonnet" and p.supports_images


def test_claude_plan_needs_no_api_key():
    """The plan signs in through `claude auth login`: no key to set, so no warning that tasks will fail."""
    for spec in ("claudecode:", "claudecode:sonnet", "claude-code:opus", "claude-plan:haiku"):
        assert _key_vendor(spec) is None, spec
    cfg = Config(provider="claudecode:sonnet", decider="local")
    assert not any("needs" in note for note in serve_notes(cfg))
    assert selected_key_report(cfg, None, None) == ["Selected model: claudecode:sonnet (needs no key)"]


def test_stream_with_fake_cli(tmp_path, monkeypatch):
    script = tmp_path / "claude.py"
    events = [
        {
            "type": "stream_event",
            "event": {"type": "content_block_delta", "delta": {"type": "text_delta", "text": "click 5 6" + chr(10)}},
        },
        {"type": "result", "is_error": False, "result": "click 5 6" + chr(10)},
    ]
    script.write_text(
        "import json, sys\nsys.stdin.read()\nfor event in " + repr(events) + ": print(json.dumps(event))\n"
    )
    monkeypatch.setattr(cc, "find_claude", lambda *a, **k: sys.executable)
    monkeypatch.setattr(cc, "build_argv", lambda _exe, _model, _system: [sys.executable, str(script)])

    async def go():
        out = []
        async for c in cc.create("m").stream([Message("system", "s"), Message("user", "u")]):
            out.append(c)
        return "".join(out)

    assert asyncio.run(go()) == "click 5 6\n"
