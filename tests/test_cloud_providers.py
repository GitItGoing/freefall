"""Amazon Bedrock and Google Vertex AI. No cloud account is used: replies come
from a stub transport, and every test hides the sign-ins of this computer.
Signatures and stream frames are checked against Amazon's own library
(fixtures/bedrock_oracle.json, which says how it was made)."""

import asyncio
import base64
import json
import os
import shutil
import signal
import stat
import sys
import time
from datetime import datetime, timezone
from pathlib import Path

import httpx
import pytest

from test_pieces import conversation

from freefall import cli
from freefall.config import Config
from freefall.providers import _http, cloud_auth, get_provider
from freefall.providers.base import Frame, Message, ProviderError, blip_delay, next_step
from freefall.providers.bedrock import _space, event_stream
from freefall.redact import redact
from freefall.safety.egress import is_local, screen_stays_local
from freefall.server.dispatch import MissingKey

ORACLE = json.loads((Path(__file__).parent / "fixtures/bedrock_oracle.json").read_text(encoding="utf-8"))
STREAM = base64.b64decode(ORACLE["stream"])
FRAME = Frame(jpeg=b"\xff\xd8\xff\xd9", width=1280, height=800, t=1.0, seq=1)
CLAUDE = "bedrock:global.anthropic.claude-opus-5-6"
ASK = [Message("system", "rules"), Message("user", "hello")]
FIND_PROGRAM = cloud_auth.find_program  # conftest.py replaces it for each test


@pytest.fixture(autouse=True)
def no_real_sign_in(monkeypatch, tmp_path):
    """No variable or file of this computer reaches a test (its cloud CLIs: conftest.py)."""
    for name in list(os.environ):
        if name.startswith(("AWS_", "GOOGLE_", "GCLOUD_", "CLOUDSDK_", "CLOUD_ML", "ANTHROPIC_VERTEX", "FREEFALL_")):
            monkeypatch.delenv(name)
    monkeypatch.setenv("HOME", str(tmp_path / "home"))
    monkeypatch.setattr(Path, "home", lambda: tmp_path / "home")
    cloud_auth.forget()
    yield
    cloud_auth.forget()


def run(monkeypatch, spec, handler, *, images=(), messages=ASK, max_tokens=600):
    """(text pieces, provider) for one turn against `handler`."""

    async def go():
        async with httpx.AsyncClient(transport=httpx.MockTransport(handler)) as c:
            monkeypatch.setattr(_http, "client", lambda base_url="": c)
            p = get_provider(spec, Config())
            return [t async for t in p.stream(messages, images=images, max_tokens=max_tokens)], p

    return asyncio.run(go())


def frame(kind, data, message_type="event", said=""):
    """One event-stream frame (its layout is checked by the Amazon fixture).
    `data` None: no payload. `said`: the :error-message header."""
    import struct
    import zlib

    payload = b"" if data is None else json.dumps(data).encode()
    name = {"event": ":event-type", "exception": ":exception-type", "error": ":error-code"}[message_type]
    heads = {name: kind, ":message-type": message_type, **({":error-message": said} if said else {})}
    head = b"".join(
        bytes([len(k)]) + k.encode() + b"\x07" + struct.pack(">H", len(v)) + v.encode() for k, v in heads.items()
    )
    msg = struct.pack(">II", 16 + len(head) + len(payload), len(head))
    msg += struct.pack(">I", zlib.crc32(msg)) + head + payload
    return msg + struct.pack(">I", zlib.crc32(msg))


def text(s):
    return frame("contentBlockDelta", {"contentBlockIndex": 0, "delta": {"text": s}})


def bedrock_env(monkeypatch, **env):
    for k, v in {"AWS_REGION": "us-east-1", "AWS_BEARER_TOKEN_BEDROCK": "test-bearer-value", **env}.items():
        monkeypatch.setenv(k, v)


# ------------------------------------------------------------ Bedrock: signing
@pytest.mark.parametrize("case", ORACLE["signatures"], ids=lambda c: c["model"][:20])
def test_signature_is_the_one_amazons_library_makes(case):
    creds = cloud_auth.AwsCredentials("AKIDEXAMPLE", "wJalrXUtnFEMI/K7MDENG+bPxRfiCYEXAMPLEKEY", case["token"])
    when = datetime.strptime(case["date"], "%Y%m%dT%H%M%SZ").replace(tzinfo=timezone.utc)
    headers = {"content-type": "application/json"}
    out = cloud_auth.sign_v4(
        "POST", case["url"], headers, case["body"].encode(), creds, case["region"], "bedrock", when
    )
    assert out["authorization"] == case["authorization"]
    assert out.get("x-amz-security-token", "") == case["token"]
    assert "secret" not in repr(creds) and "wJalr" not in repr(creds)


@pytest.mark.parametrize("case", ORACLE["signatures"], ids=lambda c: c["model"][:20])
def test_the_signed_address_and_bytes_are_the_ones_sent(monkeypatch, case):
    """A colon or slash in the model ID stays encoded on the wire, and the
    signature checks out against the request as the server gets it."""
    monkeypatch.setenv("AWS_REGION", case["region"])
    monkeypatch.setenv("AWS_ACCESS_KEY_ID", "AKIDEXAMPLE")
    monkeypatch.setenv("AWS_SECRET_ACCESS_KEY", "example-secret-value")
    monkeypatch.setenv("AWS_SESSION_TOKEN", case["token"])

    def server(req):
        assert str(req.url) == case["url"]
        when = datetime.strptime(req.headers["x-amz-date"], "%Y%m%dT%H%M%SZ").replace(tzinfo=timezone.utc)
        again = cloud_auth.sign_v4(
            "POST",
            f"https://{req.headers['host']}{req.url.raw_path.decode()}",
            {"content-type": req.headers["content-type"]},
            req.content,
            cloud_auth.AwsCredentials("AKIDEXAMPLE", "example-secret-value", case["token"]),
            case["region"],
            "bedrock",
            when,
        )
        assert req.headers["authorization"] == again["authorization"]
        return httpx.Response(200, content=STREAM)

    assert run(monkeypatch, "bedrock:" + case["model"], server)[0]


# ------------------------------------------------------------- Bedrock: stream
def test_reads_the_frames_amazons_library_reads():
    async def go(size):
        async def chunks():
            for i in range(0, len(STREAM), size):
                yield STREAM[i : i + size]

        return [{"headers": h, "payload": json.loads(p)} async for h, p in event_stream(chunks())]

    for size in (1, 7, 12, 100, len(STREAM)):
        assert asyncio.run(go(size)) == ORACLE["frames"]


def test_bedrock_turn(monkeypatch):
    bedrock_env(monkeypatch)
    seen = []

    def server(req):
        seen.append(req)
        return httpx.Response(200, content=STREAM)

    out, p = run(monkeypatch, CLAUDE, server, images=[FRAME])
    assert out == ["click 10", " 20\nsay é 日"], "thinking is not part of the reply"
    assert (p.timing.input_tokens, p.timing.output_tokens, p.timing.truncated) == (12, 7, False)
    req = seen[0]
    assert req.url.host == "bedrock-runtime.us-east-1.amazonaws.com"
    assert req.headers["authorization"] == "Bearer test-bearer-value"
    body = json.loads(req.content)
    assert body["system"] == [{"text": "rules"}]
    image, words = body["messages"][0]["content"]
    assert image == {"image": {"format": "jpeg", "source": {"bytes": FRAME.b64()}}} and words == {"text": "hello"}
    assert body["outputConfig"] == {"effort": "low"}
    assert body["inferenceConfig"] == {"maxTokens": 600 + 4096}, "no temperature: new Claude models refuse it"


def test_bedrock_joins_turns_of_one_side_and_drops_blank_ones(monkeypatch):
    bedrock_env(monkeypatch)
    seen = []

    def server(req):
        seen.append(json.loads(req.content))
        return httpx.Response(200, content=STREAM)

    talk = [Message("user", "a"), Message("user", "b"), Message("assistant", " "), Message("assistant", "c")]
    run(monkeypatch, "bedrock:openai.gpt-6-sol", server, messages=talk, images=[FRAME])
    roles = [(m["role"], len(m["content"])) for m in seen[0]["messages"]]
    assert roles == [("user", 2), ("assistant", 1), ("user", 1)]
    assert "outputConfig" not in seen[0] and "system" not in seen[0]


def bedrock_requests(monkeypatch, model, talk=None):
    bedrock_env(monkeypatch)
    seen = []

    def server(req):
        seen.append(json.loads(req.content))
        return httpx.Response(200, content=STREAM)

    for messages, images in talk or conversation():
        run(monkeypatch, "bedrock:" + model, server, messages=messages, images=images)
    return seen


@pytest.mark.parametrize(
    "model", ["global.anthropic.claude-opus-5-6", "openai.gpt-6-sol", "us.amazon.nova-2-lite-v1:0"]
)
def test_bedrock_sends_a_conversation_that_only_grows(monkeypatch, model):
    """Each picture stays in its own message, so a request starts like the one
    before it and only the newest message is new to the cache."""
    sent = bedrock_requests(monkeypatch, model)
    talks = [[[b for b in m["content"] if "cachePoint" not in b] for m in body["messages"]] for body in sent]
    for before, after in zip(talks, talks[1:]):
        assert after[: len(before)] == before and len(after) == len(before) + 2
    assert [sum("image" in b for b in m) for m in talks[-1]] == [1, 0, 1, 0, 0, 0, 3, 0, 0]
    assert all("text" in m[-1] and not any("text" in b for b in m[:-1]) for m in talks[-1]), "pictures first"


@pytest.mark.parametrize(
    "model, marks",
    [
        ("global.anthropic.claude-opus-5-6", 2),
        ("arn:aws:bedrock:us-east-1:123456789012:inference-profile/us.anthropic.claude-haiku-4-5-20251001-v1:0", 2),
        # Bedrock refuses the mark for these, and a refused first request ends the run.
        ("anthropic.claude-3-5-sonnet-20240620-v1:0", 0),
        ("us.anthropic.claude-opus-4-1-20250805-v1:0", 0),
        ("openai.gpt-6-sol", 0),
        ("us.amazon.nova-2-lite-v1:0", 0),
        ("arn:aws:bedrock:us-east-1:123456789012:application-inference-profile/abc", 0),
    ],
)
def test_bedrock_marks_the_cache_only_for_models_that_take_it(monkeypatch, model, marks):
    mark = {"cachePoint": {"type": "default"}}
    for body in bedrock_requests(monkeypatch, model):
        assert json.dumps(body).count("cachePoint") == marks
        assert (body["system"][-1] == mark) is (body["messages"][-1]["content"][-1] == mark) is (marks == 2)
    alone = bedrock_requests(monkeypatch, model, [(ASK, [FRAME])])
    assert "cachePoint" not in json.dumps(alone), "no mark outside a conversation"


def test_bedrock_keeps_a_picture_whose_message_has_no_text(monkeypatch):
    (body,) = bedrock_requests(monkeypatch, "openai.gpt-6-sol", [([Message("user", " ", images=(FRAME,))], [])])
    assert [list(b) for b in body["messages"][0]["content"]] == [["image"]]


@pytest.mark.parametrize(
    "usage, total, cached",
    [
        ({"inputTokens": 5, "cacheReadInputTokens": 900, "cacheWriteInputTokens": 95, "outputTokens": 2}, 1000, 900),
        ({"inputTokens": 7}, 7, None),
        ({}, None, None),
    ],
)
def test_bedrock_counts_cached_tokens(monkeypatch, usage, total, cached):
    bedrock_env(monkeypatch)
    body = text("ok") + frame("messageStop", {"stopReason": "end_turn"}) + frame("metadata", {"usage": usage})
    _, p = run(monkeypatch, CLAUDE, lambda req: httpx.Response(200, content=body))
    assert (p.timing.input_tokens, p.timing.cached_tokens) == (total, cached)


@pytest.mark.parametrize(
    "tail, match",
    [
        (b"", "before messageStop"),
        (text("x")[:-3], "middle of a message"),
        (b"\x00" * 40, "damaged"),
        (text("x")[:-1] + b"\x00", "damaged"),
        (b"\xff\xff\xff\xff" + text("x")[4:], "damaged"),
        (frame("contentBlockDelta", {"delta": {"text": 5}}), "invalid content block delta"),
        (frame("contentBlockDelta", ["x"]), "invalid contentBlockDelta event"),
        (frame("messageStop", {"stopReason": "content_filtered"}), "declined"),
        (frame("messageStop", {"stopReason": "guardrail_intervened"}), "guardrail"),
    ],
)
def test_a_broken_or_refused_stream_is_an_error(monkeypatch, tail, match):
    bedrock_env(monkeypatch)
    with pytest.raises(ProviderError, match=match):
        run(monkeypatch, CLAUDE, lambda req: httpx.Response(200, content=text("ok") + tail))


@pytest.mark.parametrize(
    "why, cut", [("max_tokens", True), ("model_context_window_exceeded", True), ("end_turn", False)]
)
def test_a_cut_reply_is_marked(monkeypatch, why, cut):
    bedrock_env(monkeypatch)
    body = text("ok") + frame("messageStop", {"stopReason": why})
    assert run(monkeypatch, CLAUDE, lambda req: httpx.Response(200, content=body))[1].timing.truncated is cut


@pytest.mark.parametrize(
    "kind, again",
    [("throttlingException", True), ("serviceUnavailableException", True), ("validationException", False)],
)
def test_an_error_inside_the_stream_is_tried_again_only_when_it_passes(monkeypatch, kind, again):
    bedrock_env(monkeypatch)
    body = frame(kind, {"message": "too many tokens"}, "exception")
    with pytest.raises(ProviderError, match=f"{kind}: too many tokens") as e:
        run(monkeypatch, CLAUDE, lambda req: httpx.Response(200, content=body))
    assert (blip_delay(e.value) is not None) is again


@pytest.mark.parametrize(
    "kind, data, again",
    [
        ("InternalServerError", None, True),
        ("ServiceUnavailable", {}, True),
        ("AccessDenied", None, False),
        ("ValidationError", None, False),
    ],
)
def test_an_error_frame_keeps_amazons_words(monkeypatch, kind, data, again):
    """The frames Amazon's list of errors does not name: the text is in a header."""
    bedrock_env(monkeypatch)
    body = frame(kind, data, "error", said="it did not work")
    with pytest.raises(ProviderError, match=f"{kind}: it did not work") as e:
        run(monkeypatch, CLAUDE, lambda req: httpx.Response(200, content=body))
    assert (blip_delay(e.value) is not None) is again


@pytest.mark.parametrize("own_name", [False, True])
@pytest.mark.parametrize("ending", ["", "\r", " \n"])
def test_a_refused_variable_is_named_never_its_value(monkeypatch, own_name, ending):
    """Signing in again changes nothing while the variable is set. A server
    that echoes the key without the file's line ending shows nothing either."""
    bedrock_env(monkeypatch, AWS_BEARER_TOKEN_BEDROCK="test-bearer-value" + ending)
    if own_name:
        monkeypatch.delenv("AWS_BEARER_TOKEN_BEDROCK")
        monkeypatch.setenv("MY_BEDROCK_TOKEN", "test-bearer-value" + ending)
        monkeypatch.setattr("freefall.config.DEFAULT_KEY_ENVS", {"bedrock": ["MY_BEDROCK_TOKEN"]})

    def server(req):
        assert req.headers["authorization"] == "Bearer test-bearer-value"
        return httpx.Response(403, json={"message": "test-bearer-value expired"})

    with pytest.raises(ProviderError, match="HTTP 403") as e:
        run(monkeypatch, CLAUDE, server)
    said = next_step(e.value)
    assert ("MY_BEDROCK_TOKEN" if own_name else "AWS_BEARER_TOKEN_BEDROCK") in said and "unset it" in said
    assert "may use this model" in said, "a 403 can also mean the model is not allowed"
    assert "test-bearer-value" not in str(e.value) + said and redact(said) == said


def test_refused_aws_keys_from_variables_are_named(monkeypatch):
    bedrock_env(monkeypatch, AWS_ACCESS_KEY_ID="AKIDEXAMPLE", AWS_SECRET_ACCESS_KEY="example-secret-value")
    monkeypatch.delenv("AWS_BEARER_TOKEN_BEDROCK")
    with pytest.raises(ProviderError, match="HTTP 403") as e:
        run(monkeypatch, CLAUDE, lambda req: httpx.Response(403, json={"message": "expired"}))
    said = next_step(e.value)
    assert "AWS_ACCESS_KEY_ID" in said and "example-secret-value" not in said and redact(said) == said


@pytest.mark.parametrize(
    "region, host",
    [
        ("eusc-de-east-1", "bedrock-runtime.eusc-de-east-1.amazonaws.eu"),
        ("cn-north-1", "bedrock-runtime.cn-north-1.amazonaws.com.cn"),
        ("eu-west-1", "bedrock-runtime.eu-west-1.amazonaws.com"),
    ],
)
def test_the_address_of_each_part_of_aws(monkeypatch, region, host):
    bedrock_env(monkeypatch, AWS_REGION=region)

    def server(req):
        assert req.url.host == host
        return httpx.Response(200, content=STREAM)

    assert run(monkeypatch, CLAUDE, server)[0]


@pytest.mark.parametrize("region", ["", "evil.example/x", "us east", "US-EAST-1#"])
def test_a_region_that_is_not_one_is_never_put_in_an_address(monkeypatch, region):
    bedrock_env(monkeypatch, AWS_REGION=region)
    with pytest.raises(ProviderError, match="region|AWS_REGION"):
        run(monkeypatch, CLAUDE, lambda req: pytest.fail("sent"))


@pytest.mark.parametrize(
    "model, space",
    [
        ("global.anthropic.claude-opus-5-6", "pixels"),
        ("openai.gpt-6-sol", "pixels"),
        ("us.amazon.nova-2-lite-v1:0", "norm1000"),
        ("qwen.qwen3-vl-235b-a22b", "norm1000"),
        ("arn:aws:bedrock:us-east-1:123456789012:inference-profile/us.amazon.nova-pro-v1:0", "norm1000"),
        ("arn:aws:bedrock:us-east-1::foundation-model/amazon.nova-lite-v1:0", "norm1000"),
        ("arn:aws:bedrock:us-east-1::foundation-model/qwen.qwen3-vl-235b-a22b", "norm1000"),
        ("arn:aws:bedrock:us-east-1:123456789012:inference-profile/global.anthropic.claude-opus-5-6", "pixels"),
        ("arn:aws:bedrock:us-west-2:123456789012:application-inference-profile/abc", "pixels"),
    ],
)
def test_how_each_model_writes_positions(model, space):
    assert _space(model) == space


# ---------------------------------------------------------- the AWS and gcloud CLIs
def fake_cli(monkeypatch, tmp_path, name, script):
    exe = tmp_path / name
    exe.write_text(f"#!{sys.executable}\n{script}", encoding="utf-8")
    exe.chmod(exe.stat().st_mode | stat.S_IXUSR)
    monkeypatch.setattr(cloud_auth, "find_program", lambda n: str(exe) if n == name else None)
    return exe


posix = pytest.mark.skipif(sys.platform == "win32", reason="the stand-in CLI is a script with a #! line")

AWS_STUB = """
import json, os, sys
open(os.path.join(os.path.dirname(__file__), "calls"), "a").write(" ".join(sys.argv[1:]) + "\\n")
assert not [k for k in os.environ if k.startswith("FREEFALL_") or k.endswith("_API_KEY")]
assert "GOOGLE_OAUTH_ACCESS_TOKEN" not in os.environ
if sys.argv[2] == "get":
    print("eu-west-1")
else:
    print(json.dumps({"Version": 1, "AccessKeyId": "AKIDCLI", "SecretAccessKey": "cli-secret-value",
                      "SessionToken": "cli-session-token", "Expiration": %r}))
"""


@posix
@pytest.mark.parametrize("expires, calls", [("2999-01-01T00:00:00+00:00", 1), ("2020-01-01T00:00:00+00:00", 2)])
def test_aws_cli_profile_is_used_and_kept_until_it_ends(monkeypatch, tmp_path, expires, calls):
    monkeypatch.setenv("OPENAI_API_KEY", "k" * 12)
    monkeypatch.setenv("FREEFALL_OWNER_TOKEN", "t" * 12)
    monkeypatch.setenv("GOOGLE_OAUTH_ACCESS_TOKEN", "g" * 12)
    fake_cli(monkeypatch, tmp_path, "aws", AWS_STUB % expires)
    seen = []

    def server(req):
        seen.append(req)
        return httpx.Response(200, content=STREAM)

    for _ in range(2):
        run(monkeypatch, CLAUDE, server)
    assert seen[0].url.host == "bedrock-runtime.eu-west-1.amazonaws.com"
    assert "Credential=AKIDCLI/" in seen[0].headers["authorization"]
    assert seen[0].headers["x-amz-security-token"] == "cli-session-token"
    assert (tmp_path / "calls").read_text().count("export-credentials") == calls


@posix
@pytest.mark.parametrize(
    "script, match",
    [
        ("import sys; sys.stderr.write('The SSO session has expired'); sys.exit(255)", "SSO session has expired"),
        ('print(\'{"SecretAccessKey": "cli-secret-value"\')', "unknown form"),
        ("print('[]')", "unknown form"),
        ("import time; time.sleep(60)", "did not answer"),
    ],
)
def test_aws_cli_that_fails_says_so_without_the_secret(monkeypatch, tmp_path, script, match):
    monkeypatch.setenv("AWS_REGION", "us-east-1")
    monkeypatch.setattr(cloud_auth, "CLI_TIMEOUT_S", 1.0)
    fake_cli(monkeypatch, tmp_path, "aws", script)
    with pytest.raises(ProviderError, match=match) as e:
        run(monkeypatch, CLAUDE, lambda req: pytest.fail("sent"))
    assert "aws sso login" in next_step(e.value)
    assert "cli-secret-value" not in kept_by(e.value)


def kept_by(exc):
    """All that an error and the ones behind it hold, printed or not."""
    if exc is None:
        return ""
    return (
        repr(exc) + repr(vars(exc)) + str(getattr(exc, "doc", "")) + kept_by(exc.__cause__) + kept_by(exc.__context__)
    )


@posix
def test_a_refused_aws_cli_sign_in_says_to_sign_in_again(monkeypatch, tmp_path):
    monkeypatch.setenv("AWS_REGION", "us-east-1")
    fake_cli(monkeypatch, tmp_path, "aws", AWS_STUB % "2999-01-01T00:00:00+00:00")
    with pytest.raises(ProviderError, match="HTTP 403") as e:
        run(monkeypatch, CLAUDE, lambda req: httpx.Response(403, json={"message": "expired"}))
    assert "aws sso login" in next_step(e.value)


# What AWS CLI 1.46.3 says to `configure export-credentials`; it exits with 2.
AWS_V1 = """usage: Note: AWS CLI version 2, the latest major version of the AWS CLI, is now stable and recommended for general use. For more information, see the AWS CLI version 2 installation instructions at: https://docs.aws.amazon.com/cli/latest/userguide/install-cliv2.html

usage: aws [options] <command> <subcommand> [<subcommand> ...] [parameters]
aws: error: argument subcommand: Invalid choice, valid choices are:

list                                     | get
"""


@posix
def test_aws_cli_version_1_is_named_as_the_problem(monkeypatch, tmp_path):
    monkeypatch.setenv("AWS_REGION", "us-east-1")
    fake_cli(monkeypatch, tmp_path, "aws", f"import sys; sys.stderr.write({AWS_V1!r}); sys.exit(2)")
    with pytest.raises(ProviderError, match="AWS CLI version 2 is needed") as e:
        run(monkeypatch, CLAUDE, lambda req: pytest.fail("sent"))
    assert "Install AWS CLI version 2" in next_step(e.value) and "sso login" not in next_step(e.value)


@posix
@pytest.mark.parametrize(
    "script, match",
    [
        ("import sys; sys.exit(1)", "no AWS region"),
        ("", "no AWS region"),
        (
            "import sys; sys.stderr.write('The config profile (typo) could not be found'); sys.exit(255)",
            "profile .typo. could not be found",
        ),
        ("import sys; sys.stderr.write('config file is damaged'); sys.exit(1)", "config file is damaged"),
        ("import sys; sys.exit(253)", "could not look up your region"),
        ("import time; time.sleep(60)", "did not answer"),
    ],
)
def test_a_region_lookup_that_fails_says_why(monkeypatch, tmp_path, script, match):
    monkeypatch.setenv("AWS_BEARER_TOKEN_BEDROCK", "test-bearer-value")
    monkeypatch.setattr(cloud_auth, "CLI_TIMEOUT_S", 1.0)
    fake_cli(monkeypatch, tmp_path, "aws", script)
    with pytest.raises(ProviderError, match=match) as e:
        run(monkeypatch, CLAUDE, lambda req: pytest.fail("sent"))
    assert "AWS_REGION" in next_step(e.value)


def alive(pid):
    """Running: a stopped child whose new parent has not collected it yet is not."""
    import subprocess

    state = subprocess.run(["ps", "-o", "stat=", "-p", str(pid)], capture_output=True, text=True).stdout.strip()
    return bool(state) and not state.startswith("Z")


# Like gcloud.cmd: starts the real program as a child, which keeps the output open.
LAUNCHER = """
import os, subprocess, sys
child = subprocess.Popen([sys.executable, "-c", "import time; time.sleep(30)"])
open(os.path.join(os.path.dirname(__file__), "child.part"), "w").write(str(child.pid))
os.rename(os.path.join(os.path.dirname(__file__), "child.part"), os.path.join(os.path.dirname(__file__), "child"))
"""


@posix
@pytest.mark.parametrize("launcher_waits", [True, False])
@pytest.mark.parametrize("how", ["timeout", "cancel", "windows"])
def test_a_cli_that_hangs_is_stopped_with_what_it_started(monkeypatch, tmp_path, how, launcher_waits):
    if how == "windows" and not launcher_waits:
        pytest.skip("Windows cannot find the children of a program that has ended; the wait still has its limit")
    exe = fake_cli(monkeypatch, tmp_path, "gcloud", LAUNCHER + ("child.wait()" if launcher_waits else ""))
    monkeypatch.setattr(cloud_auth, "CLI_TIMEOUT_S", 30.0 if how == "cancel" else 3.0)
    if how == "windows":  # its taskkill, which here logs what it was asked and does it
        folder = tmp_path / "System32"
        folder.mkdir()
        (folder / "taskkill.exe").write_text(
            f"#!{sys.executable}\nimport os, signal, sys\n"
            f"open({str(tmp_path / 'asked')!r}, 'w').write(' '.join(sys.argv[1:-1]))\n"
            "os.killpg(int(sys.argv[-1]), signal.SIGKILL)\n",
            encoding="utf-8",
        )
        (folder / "taskkill.exe").chmod(0o755)
        monkeypatch.setenv("SystemRoot", str(tmp_path))
        monkeypatch.setattr(sys, "platform", "win32")

    async def go():
        task = asyncio.create_task(cloud_auth.run_program([str(exe)], "advice"))
        while not (tmp_path / "child").exists() and not task.done():
            await asyncio.sleep(0.02)
        if how == "cancel":
            task.cancel()
        start = time.monotonic()
        with pytest.raises(asyncio.CancelledError if how == "cancel" else ProviderError):
            await task
        return time.monotonic() - start

    took = asyncio.run(go())
    child = int((tmp_path / "child").read_text())
    try:
        assert took < 10, "it did not wait for the child to end by itself"
        for _ in range(100):
            if not alive(child):
                break
            time.sleep(0.02)
        assert not alive(child)
    finally:
        try:
            os.kill(child, signal.SIGKILL)
        except ProcessLookupError:
            pass
    if how == "windows":
        assert (tmp_path / "asked").read_text() == "/T /F /PID"


@posix
def test_a_child_that_cannot_be_stopped_does_not_hold_the_call(monkeypatch, tmp_path):
    exe = fake_cli(monkeypatch, tmp_path, "gcloud", LAUNCHER + "child.wait()")
    monkeypatch.setattr(cloud_auth, "CLI_TIMEOUT_S", 1.0)
    monkeypatch.setattr(cloud_auth, "STOP_WAIT_S", 0.5)
    monkeypatch.setattr(os, "killpg", lambda pid, sig: (_ for _ in ()).throw(PermissionError()))
    start = time.monotonic()
    try:
        with pytest.raises(ProviderError, match="did not answer"):
            asyncio.run(cloud_auth.run_program([str(exe)], "advice"))
        assert time.monotonic() - start < 10
    finally:
        if (tmp_path / "child").exists():
            os.kill(int((tmp_path / "child").read_text()), signal.SIGKILL)


# ------------------------------------------------------------- finding the CLIs
def program(folder, name):
    folder.mkdir(exist_ok=True)
    (folder / name).write_text("x", encoding="utf-8")
    (folder / name).chmod(0o755)
    return str(folder / name)


@pytest.mark.parametrize("pathext", [None, "", ".COM;.EXE;.BAT;.CMD"])
def test_on_windows_the_current_folder_is_never_searched(monkeypatch, tmp_path, pathext):
    here, there = tmp_path / "Downloads", tmp_path / "sdk"
    for name in ("ff-cli.exe", "ff-cli.cmd", "ff-cli"):
        program(here, name)
    program(there, "ff-cli")  # Google's shell script, next to the .cmd
    real = program(there, "ff-cli.cmd")
    monkeypatch.chdir(here)
    monkeypatch.setattr(sys, "platform", "win32")
    # What Windows says by default: "look in the current folder first".
    says_yes = type("winapi", (), {"NeedCurrentDirectoryForExePath": staticmethod(lambda name: True)})
    monkeypatch.setattr(shutil, "_winapi", says_yes, raising=False)
    monkeypatch.delenv("PATHEXT", raising=False)
    if pathext is not None:
        monkeypatch.setenv("PATHEXT", pathext)
    monkeypatch.setenv("PATH", os.pathsep.join(["", ".", str(tmp_path / "none"), str(there)]))
    assert FIND_PROGRAM("ff-cli") == real
    monkeypatch.setenv("PATH", os.pathsep.join(["", "."]))
    assert FIND_PROGRAM("ff-cli") is None


@posix
def test_a_program_is_found_by_its_name_on_path_or_where_it_installs(monkeypatch, tmp_path):
    monkeypatch.setenv("PATH", os.pathsep.join(["", str(tmp_path / "a"), str(tmp_path / "b")]))
    (tmp_path / "a" / "ff-cli").mkdir(parents=True)  # a folder, not a program
    assert FIND_PROGRAM("ff-cli") is None
    (tmp_path / "home/.local").mkdir(parents=True)
    usual = program(tmp_path / "home/.local/bin", "ff-cli")
    assert FIND_PROGRAM("ff-cli") == usual
    first = program(tmp_path / "b", "ff-cli")
    assert FIND_PROGRAM("ff-cli") == first
    os.chmod(first, 0o644)
    assert FIND_PROGRAM("ff-cli") == usual, "a file that cannot run is passed over"


# --------------------------------------------------------------------- Vertex
def sse(*events):
    return httpx.Response(200, text="".join(f"data: {json.dumps(e)}\n\n" for e in events))


CLAUDE_REPLY = (
    {"type": "message_start", "message": {"usage": {"input_tokens": 3}}},
    {"type": "content_block_delta", "delta": {"type": "thinking_delta", "thinking": "hm"}},
    {"type": "content_block_delta", "delta": {"type": "text_delta", "text": "ok"}},
    {"type": "message_delta", "delta": {"stop_reason": "end_turn"}, "usage": {"output_tokens": 2}},
    {"type": "message_stop"},
)
GEMINI_REPLY = ({"candidates": [{"content": {"parts": [{"text": "ok"}]}, "finishReason": "STOP"}]},)


def vertex_env(monkeypatch, **env):
    for k, v in {"GOOGLE_CLOUD_PROJECT": "my-project", "GOOGLE_OAUTH_ACCESS_TOKEN": "test-token-value", **env}.items():
        monkeypatch.setenv(k, v)


@pytest.mark.parametrize(
    "location, host",
    [
        (None, "aiplatform.googleapis.com"),
        ("us", "aiplatform.us.rep.googleapis.com"),
        ("eu", "aiplatform.eu.rep.googleapis.com"),
        ("us-east5", "us-east5-aiplatform.googleapis.com"),
    ],
)
def test_vertex_claude_turn(monkeypatch, location, host):
    vertex_env(monkeypatch, **({"GOOGLE_CLOUD_LOCATION": location} if location else {}))
    seen = []

    def server(req):
        seen.append(req)
        return sse(*CLAUDE_REPLY)

    out, p = run(monkeypatch, "vertex:claude-opus-5-6", server, images=[FRAME])
    assert out == ["ok"] and (p.timing.input_tokens, p.timing.output_tokens) == (3, 2)
    where = location or "global"
    assert str(seen[0].url) == (
        f"https://{host}/v1/projects/my-project/locations/{where}"
        "/publishers/anthropic/models/claude-opus-5-6:streamRawPredict"
    )
    assert seen[0].headers["authorization"] == "Bearer test-token-value" and "x-api-key" not in seen[0].headers
    body = json.loads(seen[0].content)
    assert "model" not in body and body["anthropic_version"] == "vertex-2023-10-16" and body["stream"] is True
    assert body["max_tokens"] == 600 + 4096 and body["output_config"] == {"effort": "low"}


OVERLOADED = {"type": "error", "error": {"type": "overloaded_error", "message": "Overloaded"}}


@pytest.mark.parametrize(
    "spec, events, status",
    [
        ("vertex:claude-opus-5-6", (OVERLOADED,), 529),
        ("anthropic:claude-opus-5-6", (OVERLOADED,), 529),
        ("vertex:claude-opus-5-6", ({"type": "error", "error": {"type": "rate_limit_error"}},), 429),
        ("vertex:claude-opus-5-6", ({"type": "error", "error": {"type": "api_error"}},), 500),
        ("vertex:claude-opus-5-6", ({"type": "error", "error": {"type": "timeout_error"}},), 504),
        ("vertex:claude-opus-5-6", (CLAUDE_REPLY[0],), 502),  # ends before message_stop
        ("vertex:claude-opus-5-6", ({"type": "error", "error": {"type": "invalid_request_error"}},), None),
        ("vertex:claude-opus-5-6", ({"type": "error", "error": "?"},), None),
        ("vertex:claude-opus-5-6", ({"type": "error"},), None),
        ("vertex:gemini-3.8-flash", ({"error": {"code": 503, "status": "UNAVAILABLE"}},), 503),
        ("vertex:gemini-3.8-flash", ({"error": {"code": 400, "status": "INVALID_ARGUMENT"}},), 400),
        ("vertex:gemini-3.8-flash", ({"error": {"code": "503", "status": "?"}},), None),
        ("vertex:gemini-3.8-flash", ({"error": "?"},), None),
    ],
)
def test_a_passing_error_inside_the_stream_is_tried_again(monkeypatch, spec, events, status):
    vertex_env(monkeypatch)
    monkeypatch.setenv("ANTHROPIC_API_KEY", "test-key-value")
    with pytest.raises(ProviderError, match="Anthropic|Gemini") as e:
        run(monkeypatch, spec, lambda req: sse(*events))
    assert e.value.status == status
    assert (blip_delay(e.value) is not None) is (status not in (None, 400))


def test_an_overloaded_reply_is_tried_again(monkeypatch):
    vertex_env(monkeypatch)
    with pytest.raises(ProviderError, match="HTTP 529") as e:
        run(monkeypatch, "vertex:claude-opus-5-6", lambda req: httpx.Response(529, json=OVERLOADED))
    assert blip_delay(e.value) == 1.0 and "Try again" in next_step(e.value)


@pytest.mark.parametrize("model", ["claude-opus-5-6", "gemini-3.8-flash"])
def test_a_refused_google_variable_is_named_never_its_value(monkeypatch, tmp_path, model):
    vertex_env(monkeypatch, GOOGLE_OAUTH_ACCESS_TOKEN="test-token-value\r")
    adc(monkeypatch, tmp_path, USER_ADC)

    def server(req):
        assert req.headers["authorization"] == "Bearer test-token-value"
        return httpx.Response(401, json={"error": {"message": "test-token-value expired"}})

    with pytest.raises(ProviderError, match="HTTP 401") as e:
        run(monkeypatch, "vertex:" + model, server)
    said = next_step(e.value)
    assert "GOOGLE_OAUTH_ACCESS_TOKEN" in said and "unset it" in said
    assert "test-token-value" not in str(e.value) + said and redact(said) == said


def test_vertex_gemini_turn(monkeypatch):
    vertex_env(monkeypatch)
    seen = []

    def server(req):
        seen.append(req)
        return sse(*GEMINI_REPLY)

    out, p = run(monkeypatch, "vertex:google/gemini-3.8-flash", server, images=[FRAME])
    assert out == ["ok"] and p.name == "vertex:gemini-3.8-flash" and p.coordinate_space == "norm1000"
    assert str(seen[0].url) == (
        "https://aiplatform.googleapis.com/v1/projects/my-project/locations/global"
        "/publishers/google/models/gemini-3.8-flash:streamGenerateContent?alt=sse"
    )
    assert seen[0].headers["authorization"] == "Bearer test-token-value" and "x-goog-api-key" not in seen[0].headers


@pytest.mark.parametrize(
    "model, reply, key", [("claude-opus-5-6", CLAUDE_REPLY, "messages"), ("gemini-3.8-flash", GEMINI_REPLY, "contents")]
)
def test_vertex_sends_pieces_like_the_labs_own_api(monkeypatch, model, reply, key):
    vertex_env(monkeypatch)
    for name in ("ANTHROPIC_API_KEY", "GEMINI_API_KEY"):
        monkeypatch.setenv(name, "test-key-value")
    seen = {}

    def server(req):
        seen.setdefault(req.url.host.startswith("aiplatform"), []).append(json.loads(req.content))
        return sse(*reply)

    for messages, images in conversation():
        for vendor in ("vertex", "anthropic" if key == "messages" else "gemini"):
            run(monkeypatch, f"{vendor}:{model}", server, messages=messages, images=images)
    assert len(seen[True]) == 5
    for cloud, own in zip(seen[True], seen[False]):
        own.pop("model", None)
        assert cloud.pop("anthropic_version", None) == ("vertex-2023-10-16" if key == "messages" else None)
        assert cloud == own
    assert ("cache_control" if key == "messages" else "MEDIA_RESOLUTION_LOW") in json.dumps(seen[True][1])


@pytest.mark.parametrize("model", ["llama-4", "claude-x/../../evil", "claude-opus-5-6?x=1", "gemini-", "meta/claude-1"])
def test_vertex_refuses_other_models(model):
    with pytest.raises(ProviderError, match="not a Claude or Gemini model"):
        get_provider("vertex:" + model, Config())


@pytest.mark.parametrize(
    "env, match",
    [
        ({"GOOGLE_CLOUD_PROJECT": ""}, "GOOGLE_CLOUD_PROJECT"),
        ({"GOOGLE_CLOUD_PROJECT": "a/b"}, "GOOGLE_CLOUD_PROJECT"),
        ({"GOOGLE_CLOUD_LOCATION": "evil.example/"}, "GOOGLE_CLOUD_LOCATION"),
    ],
)
def test_vertex_project_and_location_are_checked(monkeypatch, env, match):
    vertex_env(monkeypatch, **env)
    with pytest.raises(ProviderError, match=match):
        run(monkeypatch, "vertex:claude-opus-5-6", lambda req: pytest.fail("sent"))


def adc(monkeypatch, tmp_path, data):
    path = tmp_path / "adc.json"
    path.write_text(data if isinstance(data, str) else json.dumps(data), encoding="utf-8")
    monkeypatch.setenv("GOOGLE_APPLICATION_CREDENTIALS", str(path))
    return path


USER_ADC = {
    "type": "authorized_user",
    "client_id": "id",
    "client_secret": "client-secret-value",
    "refresh_token": "refresh-token-value",
    "quota_project_id": "from-file",
}


def test_google_user_sign_in_is_exchanged_once_and_names_the_project(monkeypatch, tmp_path):
    adc(monkeypatch, tmp_path, USER_ADC)
    asked = []

    def server(req):
        if req.url.host == "oauth2.googleapis.com":
            asked.append(req.content.decode())
            return httpx.Response(200, json={"access_token": "fresh-token", "expires_in": 3599})
        assert req.headers["authorization"] == "Bearer fresh-token" and "/projects/from-file/" in str(req.url)
        return sse(*CLAUDE_REPLY)

    for _ in range(2):
        assert run(monkeypatch, "vertex:claude-opus-5-6", server)[0] == ["ok"]
    assert len(asked) == 1 and "grant_type=refresh_token" in asked[0] and "refresh-token-value" in asked[0]


def test_google_service_account_signs_its_own_request(monkeypatch, tmp_path):
    import jwt
    from cryptography.hazmat.primitives import serialization
    from cryptography.hazmat.primitives.asymmetric import rsa

    key = rsa.generate_private_key(public_exponent=65537, key_size=2048)
    pem = key.private_bytes(
        serialization.Encoding.PEM, serialization.PrivateFormat.PKCS8, serialization.NoEncryption()
    ).decode()
    who = "robot@my-project.iam.gserviceaccount.example"
    adc(
        monkeypatch,
        tmp_path,
        {
            "type": "service_account",
            "client_email": who,
            "private_key": pem,
            "private_key_id": "k1",
            "project_id": "p-1",
        },
    )

    def server(req):
        if req.url.host != "oauth2.googleapis.com":
            assert "/projects/p-1/" in str(req.url)
            return sse(*GEMINI_REPLY)
        form = httpx.QueryParams(req.content.decode())
        claims = jwt.decode(form["assertion"], key.public_key(), ["RS256"], audience=cloud_auth.GOOGLE_TOKEN_URL)
        assert claims["iss"] == who and claims["exp"] - claims["iat"] == 3600 and claims["iat"] <= time.time()
        return httpx.Response(200, json={"access_token": "robot-token", "expires_in": 3599})

    assert run(monkeypatch, "vertex:gemini-3.8-flash", server)[0] == ["ok"]


@pytest.mark.parametrize(
    "data, match",
    [
        ("{not json client-secret-value", "cannot read"),
        ({"type": "authorized_user", "client_id": "x"}, "not complete"),
        ({"type": "service_account", "client_email": "x", "private_key": "client-secret-value"}, "not complete"),
        ({"type": "external_account"}, "no Google Cloud sign-in"),
        (USER_ADC, "refused the sign-in .HTTP 400: invalid_grant"),
    ],
)
def test_google_sign_in_that_fails_says_so_without_the_secret(monkeypatch, tmp_path, data, match):
    adc(monkeypatch, tmp_path, data)
    monkeypatch.setenv("GOOGLE_CLOUD_PROJECT", "my-project")

    def server(req):
        assert req.url.host == "oauth2.googleapis.com", "nothing goes to the model without a sign-in"
        return httpx.Response(400, json={"error": "invalid_grant"})

    with pytest.raises(ProviderError, match=match) as e:
        run(monkeypatch, "vertex:claude-opus-5-6", server)
    assert "gcloud auth application-default login" in next_step(e.value)
    assert "GOOGLE_APPLICATION_CREDENTIALS" in next_step(e.value) or "no Google Cloud sign-in" in str(e.value)
    assert "client-secret-value" not in kept_by(e.value)


def test_a_cloud_cli_gets_no_key_that_is_not_its_own(monkeypatch):
    monkeypatch.setattr("freefall.redact._extra_envs", set())
    Config().set_key_env("bedrock", "MY_BEDROCK_PASS")  # --key-env bedrock=MY_BEDROCK_PASS
    keys = ["MY_BEDROCK_PASS", "AWS_BEARER_TOKEN_BEDROCK", "GOOGLE_OAUTH_ACCESS_TOKEN", "OPENAI_API_KEY"]
    for name in [*keys, "FREEFALL_OWNER_TOKEN", "AWS_PROFILE"]:
        monkeypatch.setenv(name, "x" * 12)
    env = cloud_auth._program_env()
    assert not {*keys, "FREEFALL_OWNER_TOKEN"} & set(env) and env["AWS_PROFILE"] and "PATH" in env


@posix
def test_other_google_credential_files_go_through_gcloud(monkeypatch, tmp_path):
    adc(monkeypatch, tmp_path, {"type": "external_account"})
    monkeypatch.setenv("GOOGLE_CLOUD_PROJECT", "my-project")
    fake_cli(
        monkeypatch,
        tmp_path,
        "gcloud",
        "import os, sys; assert sys.argv[1:] == ['auth', 'application-default', 'print-access-token'];"
        "assert 'AWS_BEARER_TOKEN_BEDROCK' not in os.environ and os.environ['AWS_ACCESS_KEY_ID']; print('cli-token')",
    )
    monkeypatch.setenv("AWS_BEARER_TOKEN_BEDROCK", "b" * 12)
    monkeypatch.setenv("AWS_ACCESS_KEY_ID", "AKIDEXAMPLE")  # a credential file for AWS workloads needs it

    def server(req):
        assert req.headers["authorization"] == "Bearer cli-token"
        return sse(*CLAUDE_REPLY)

    assert run(monkeypatch, "vertex:claude-opus-5-6", server)[0] == ["ok"]


@posix
@pytest.mark.parametrize(
    "script, match",
    [
        ("import sys; sys.stderr.write('Reauthentication is needed'); sys.exit(1)", "Reauthentication is needed"),
        ("", "no access token"),
        ("print('two words')", "no access token"),
    ],
)
def test_gcloud_that_fails_says_so(monkeypatch, tmp_path, script, match):
    monkeypatch.setenv("GOOGLE_CLOUD_PROJECT", "my-project")
    fake_cli(monkeypatch, tmp_path, "gcloud", script)
    with pytest.raises(ProviderError, match=match) as e:
        run(monkeypatch, "vertex:claude-opus-5-6", lambda req: pytest.fail("sent"))
    assert "gcloud auth application-default login" in next_step(e.value)


def test_signing_in_to_another_google_account_is_seen_at_once(monkeypatch, tmp_path):
    def server(req):
        if req.url.host == "oauth2.googleapis.com":
            who = httpx.QueryParams(req.content.decode())["refresh_token"]
            return httpx.Response(200, json={"access_token": "token-of-" + who, "expires_in": 3599})
        used.append((req.headers["authorization"], req.url.path.split("/")[3]))
        return sse(*CLAUDE_REPLY)

    used = []
    for who in "ab":  # the same file, the same size
        path = adc(monkeypatch, tmp_path, {**USER_ADC, "refresh_token": who, "quota_project_id": "project-" + who})
        os.utime(path, (1_800_000_000, 1_800_000_000 + ord(who)))
        run(monkeypatch, "vertex:claude-opus-5-6", server)
    assert used == [("Bearer token-of-a", "project-a"), ("Bearer token-of-b", "project-b")]


def test_a_refused_token_is_not_used_again(monkeypatch, tmp_path):
    adc(monkeypatch, tmp_path, USER_ADC)
    asked = []

    def server(req):
        if req.url.host == "oauth2.googleapis.com":
            asked.append(1)
            return httpx.Response(200, json={"access_token": "revoked", "expires_in": 3599})
        return httpx.Response(401, json=[{"error": {"message": "no", "status": "UNAUTHENTICATED"}}])

    for _ in range(2):
        with pytest.raises(ProviderError, match="HTTP 401") as e:
            run(monkeypatch, "vertex:gemini-3.8-flash", server)
        assert "gcloud" in next_step(e.value)
    assert len(asked) == 2


# --------------------------------------------- before a task, doctor, disclosure
def test_a_sign_in_counts_as_a_key_and_nothing_is_started(monkeypatch, tmp_path):
    cfg = Config()
    for vendor in ("bedrock", "vertex", "anthropic", "openai"):
        monkeypatch.delenv("ANTHROPIC_API_KEY", raising=False)
        monkeypatch.delenv("CLAUDE_API_KEY", raising=False)
        monkeypatch.delenv("OPENAI_API_KEY", raising=False)
        assert not cfg.can_sign_in(vendor)
    monkeypatch.setattr(asyncio, "create_subprocess_exec", lambda *a, **k: pytest.fail("started a program"))
    monkeypatch.setattr(cloud_auth, "find_program", lambda name: "/x/" + name)
    assert cfg.can_sign_in("bedrock") and cfg.can_sign_in("vertex") and not cfg.can_sign_in("anthropic")
    monkeypatch.setattr(cloud_auth, "find_program", lambda name: None)
    monkeypatch.setenv("AWS_ACCESS_KEY_ID", "AKIDEXAMPLE")
    assert not cfg.can_sign_in("bedrock"), "half a key is not a key"
    monkeypatch.setenv("AWS_SECRET_ACCESS_KEY", "example-secret-value")
    assert cfg.can_sign_in("bedrock")
    adc(monkeypatch, tmp_path, USER_ADC)
    assert cfg.can_sign_in("vertex")


def test_missing_sign_in_says_what_to_do():
    assert "AWS_BEARER_TOKEN_BEDROCK" in str(MissingKey("bedrock", "AWS_BEARER_TOKEN_BEDROCK", "linux"))
    said = str(MissingKey("vertex", "GOOGLE_OAUTH_ACCESS_TOKEN", "linux"))
    assert said.startswith("No sign-in for Google Vertex AI.") and "gcloud auth application-default login" in said


def test_doctor_pings_a_cloud_account_only_when_chosen(monkeypatch):
    bedrock_env(monkeypatch)
    for name in ("OPENAI_API_KEY", "ANTHROPIC_API_KEY", "GEMINI_API_KEY", "GOOGLE_API_KEY", "OPENROUTER_API_KEY"):
        monkeypatch.delenv(name, raising=False)
    monkeypatch.delenv("DEEPSEEK_API_KEY", raising=False)
    cfg = Config()
    assert cli._ping_specs(cfg) == []
    cfg.provider = CLAUDE
    assert cli._ping_specs(cfg) == [CLAUDE]


@pytest.mark.parametrize(
    "env, spec, why",
    [
        ({"AWS_BEARER_TOKEN_BEDROCK": "test-bearer-value"}, CLAUDE, "no AWS region"),
        ({"AWS_ACCESS_KEY_ID": "AKIDEXAMPLE", "AWS_SECRET_ACCESS_KEY": "example-value"}, CLAUDE, "no AWS region"),
        ({"AWS_BEARER_TOKEN_BEDROCK": "test-bearer-value", "AWS_REGION": "US EAST"}, CLAUDE, "not a region name"),
        ({"AWS_BEARER_TOKEN_BEDROCK": "test-bearer-value", "AWS_DEFAULT_REGION": "eu-west-1"}, CLAUDE, None),
        ({"GOOGLE_OAUTH_ACCESS_TOKEN": "test-token-value"}, "vertex:claude-opus-5-6", "no Google Cloud project"),
        (
            {"GOOGLE_OAUTH_ACCESS_TOKEN": "test-token-value", "GOOGLE_CLOUD_PROJECT": "p-1"},
            "vertex:gemini-3.8-flash",
            None,
        ),
        ({"OPENAI_API_KEY": "test-key-value"}, "openai:gpt-6-luna", None),
    ],
)
def test_doctor_and_serve_say_that_a_region_or_project_is_missing(monkeypatch, env, spec, why):
    for k, v in env.items():
        monkeypatch.setenv(k, v)
    cfg = Config(provider=spec, decider="local", stt="off")
    fixes, notes = cli.doctor_fixes([], set(), {"ollama"}, cfg), cli.serve_notes(cfg)
    if why is None:
        assert fixes == [] and "cannot be used yet" not in " ".join(notes)
    else:
        assert len(fixes) == 1 and why in fixes[0]
        assert why in notes[-1] and "restart this brain" in notes[-1]


def test_a_region_only_the_aws_cli_knows_is_not_called_missing(monkeypatch, tmp_path):
    monkeypatch.setattr(asyncio, "create_subprocess_exec", lambda *a, **k: pytest.fail("started a program"))
    monkeypatch.setattr(cloud_auth, "find_program", lambda name: "/x/" + name)
    assert cloud_auth.missing("bedrock") is None
    adc(monkeypatch, tmp_path, USER_ADC)
    assert cloud_auth.missing("vertex") is None, "the credential file names the project"
    adc(monkeypatch, tmp_path, {**USER_ADC, "quota_project_id": ""})
    assert "no Google Cloud project" in cloud_auth.missing("vertex")


@pytest.mark.parametrize(
    "name, spec",
    [
        ("AWS_BEARER_TOKEN_BEDROCK", CLAUDE),
        ("GOOGLE_OAUTH_ACCESS_TOKEN", "vertex:claude-opus-5-6"),
        ("ANTHROPIC_API_KEY", "anthropic:claude-opus-5-6"),
    ],
)
@pytest.mark.parametrize("odd", ["{}\r", " {}\n", "ab\r{}"])
def test_ping_never_prints_a_key(monkeypatch, name, spec, odd):
    """A real connection: httpx quotes a header it refuses, with the key in it."""
    import http.server
    import threading

    class Refuses(http.server.BaseHTTPRequestHandler):
        def do_POST(self):
            self.rfile.read(int(self.headers["content-length"]))
            key = self.headers.get("authorization") or self.headers.get("x-api-key")
            body = json.dumps({"error": {"message": f"refused {key.split()[-1]}"}}).encode()
            self.send_response(403)
            self.send_header("content-length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)

        def log_message(self, *args):
            pass

    bedrock_env(monkeypatch)
    vertex_env(monkeypatch)
    monkeypatch.setenv(name, odd.format("plain-words-as-a-key"))
    server = http.server.HTTPServer(("127.0.0.1", 0), Refuses)
    threading.Thread(target=server.serve_forever, daemon=True).start()
    for vendor in ("BEDROCK", "VERTEX", "ANTHROPIC"):
        monkeypatch.setenv(f"FREEFALL_{vendor}_BASE_URL", f"http://127.0.0.1:{server.server_port}")

    async def go():
        try:
            return await cli._ping(spec, Config())
        finally:
            await _http.aclose_all()

    try:
        ok, said = asyncio.run(go())
    finally:
        server.shutdown()
        server.server_close()
    assert not ok and said.startswith("FAIL") and "plain-words-as-a-key" not in said
    assert ("HTTP 403" in said) is not odd.startswith("ab"), "a stray line ending is not part of the key"


def test_a_variable_with_only_spaces_is_not_a_key(monkeypatch):
    monkeypatch.setenv("AWS_BEARER_TOKEN_BEDROCK", " \r\n")
    cfg = Config()
    assert cfg.api_key("bedrock") is None and cfg.api_key_source("bedrock") is None and not cfg.can_sign_in("bedrock")


def test_the_screen_leaves_this_computer():
    cfg = Config(provider=CLAUDE, decider="local")
    assert not is_local("provider", CLAUDE, cfg) and not is_local("provider", "vertex:claude-opus-5-6", cfg)
    assert not screen_stays_local(cfg)


@pytest.mark.parametrize(
    "said",
    [
        "key ABSKQmVkcm9ja0FQSUtleS1leGFtcGxl was refused",
        "x-amz-security-token:QmVkcm9ja0FQSUtleS1leGFtcGxl",
        "ya29.QmVkcm9ja0FQSUtleS1leGFtcGxl",
    ],
)
def test_cloud_credentials_are_scrubbed(said):
    assert "QmVkcm9ja0FQSUtleS1leGFtcGxl" not in redact(said)


# ------------------------------------------------------ Claude: room to think
@pytest.mark.parametrize(
    "model, thinks",
    [
        ("claude-opus-5-6", True),
        ("claude-haiku-5-5", True),
        ("claude-fable-5-2", True),
        ("claude-haiku-4-5", False),
        ("claude-opus-4-5@20251101", False),
        ("claude-3-5-sonnet-20241022", False),
    ],
)
def test_only_claude_5_and_later_get_an_effort(monkeypatch, model, thinks):
    monkeypatch.setenv("ANTHROPIC_API_KEY", "test-key-value")
    seen = []

    def server(req):
        seen.append(json.loads(req.content))
        return sse(*CLAUDE_REPLY)

    run(monkeypatch, "anthropic:" + model, server)
    assert seen[0].get("output_config") == ({"effort": "low"} if thinks else None)
    assert seen[0]["max_tokens"] == (600 + 4096 if thinks else 600)


def test_claude_that_declines_is_an_error_not_an_empty_turn(monkeypatch):
    monkeypatch.setenv("ANTHROPIC_API_KEY", "test-key-value")
    stop = {"type": "message_delta", "delta": {"stop_reason": "refusal"}, "usage": {"output_tokens": 0}}
    with pytest.raises(ProviderError, match="declined"):
        run(monkeypatch, "anthropic:claude-opus-5-6", lambda req: sse(stop, {"type": "message_stop"}))
