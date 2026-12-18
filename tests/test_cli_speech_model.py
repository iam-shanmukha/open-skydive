"""`openskydive speech-model ...` must reach its handler (README: on-device speech models on Linux)."""

import pytest

from openskydive import cli


@pytest.mark.parametrize("argv", [["speech-model", "status"], ["speech-model", "install"], ["speech-model", "remove"]])
def test_speech_model_subcommands_have_a_handler(argv):
    args = cli.build_parser().parse_args(argv)
    assert args.func is cli.cmd_speech_model


def test_speech_model_unknown_model_is_refused(capsys):
    assert cli.main(["speech-model", "install", "nope:v0"]) == 2
    assert "Unknown speech model" in capsys.readouterr().out
