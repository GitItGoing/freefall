"""Sign-in for models in the user's own AWS or Google Cloud account.

Both clouds take a short-lived credential instead of an API key. Freefall
finds the one the user already set up, in this order, and never stores it:

AWS (`bedrock:`)
1. AWS_BEARER_TOKEN_BEDROCK, an Amazon Bedrock API key (Config.api_key).
2. AWS_ACCESS_KEY_ID and AWS_SECRET_ACCESS_KEY (and AWS_SESSION_TOKEN).
3. The AWS CLI version 2, for profiles and single sign-on:
   `aws configure export-credentials --format process`.

Google Cloud (`vertex:`)
1. GOOGLE_OAUTH_ACCESS_TOKEN, a token the user made (Config.api_key).
2. Application Default Credentials: the file GOOGLE_APPLICATION_CREDENTIALS
   names, else the one `gcloud auth application-default login` writes.
3. The gcloud CLI, for the kinds of credential file not read here.

`ready` answers "is there anything to sign in with" for doctor and the check
before a task, and `missing` "is there a region or project". They look at
variables and files only: no program is started. Real credentials are resolved
inside a model call.
"""

from __future__ import annotations

import asyncio
import hashlib
import hmac
import json
import os
import re
import signal
import sys
import time
from dataclasses import dataclass, field
from datetime import datetime, timezone
from pathlib import Path
from typing import Any
from urllib.parse import parse_qsl, quote, urlsplit

from ..redact import key_env_names, redact_provider_text
from .base import ProviderError

# A single sign-on refresh goes over the network; more than this is a hang.
CLI_TIMEOUT_S = 30.0
# How long to wait for a CLI that was stopped to end.
STOP_WAIT_S = 2.0
# Fetch a new credential this long before the old one ends, so one never
# expires between signing a request and the server reading it.
EARLY_S = 300.0
# `gcloud ... print-access-token` does not say when its token ends.
UNKNOWN_LIFETIME_S = 300.0

GOOGLE_TOKEN_URL = "https://oauth2.googleapis.com/token"
GOOGLE_SCOPE = "https://www.googleapis.com/auth/cloud-platform"

AWS_ADVICE = (
    "Sign in to AWS again (for example aws sso login), and check that your account may use this model in this region."
)
GOOGLE_ADVICE = "Sign in again with gcloud auth application-default login, and check that your Google Cloud project may use this model."

# How to set each one up, for the messages that say it is missing.
SETUP = {
    "bedrock": "Set AWS_BEARER_TOKEN_BEDROCK to a Bedrock API key, or install AWS CLI version 2 and sign in",
    "vertex": "Install the gcloud CLI and run gcloud auth application-default login",
}

_REGION = re.compile(r"[a-z0-9]+(?:-[a-z0-9]+)*")
_PROJECT = re.compile(r"[a-z0-9][a-z0-9.:-]*")


@dataclass(frozen=True)
class AwsCredentials:
    access_key: str
    secret_key: str = field(repr=False)
    token: str = field(default="", repr=False)


# (what, whose) -> (credential, time.time() when it ends). The brain makes a
# new provider for every task; starting a cloud CLI each time would cost each
# task a second or more.
_cache: dict[tuple[str, ...], tuple[Any, float]] = {}


def aws_advice(variable: str = "") -> str:
    """What to do when AWS refuses the sign-in. One from a variable (`variable`,
    or the AWS key ones) is always used first, so signing in again changes nothing."""
    if not variable and _aws_env():
        variable = "AWS_ACCESS_KEY_ID and AWS_SECRET_ACCESS_KEY"
    if not variable:
        return AWS_ADVICE
    return (
        f"Freefall signed in with {variable}. Replace it, or unset it to use your AWS CLI sign-in, then start "
        "Freefall again. Also check that your account may use this model in this region."
    )


def google_advice(variable: str = "") -> str:
    """As aws_advice, for Google Cloud."""
    what = "it"
    if not variable and os.environ.get("GOOGLE_APPLICATION_CREDENTIALS"):
        variable, what = "GOOGLE_APPLICATION_CREDENTIALS", "the file it names"
    if not variable:
        return GOOGLE_ADVICE
    return (
        f"Freefall signed in with {variable}. Replace {what}, or unset it and run gcloud auth application-default "
        "login, then start Freefall again. Also check that your Google Cloud project may use this model."
    )


def forget() -> None:
    """Drop cached credentials: the server refused one, or a test starts."""
    _cache.clear()


def _cached(key: tuple[str, ...]) -> Any:
    value, ends = _cache.get(key, (None, 0.0))
    return value if ends - EARLY_S > time.time() else None


# ------------------------------------------------------------------ programs
def find_program(name: str) -> str | None:
    """`name` on PATH, else in the usual install folders: an app started from
    the desktop often gets a shorter PATH than a terminal. A folder that is
    not absolute is skipped, so a program in the current folder is never run.
    Not shutil.which: on Windows it looks in the current folder first."""
    home = Path.home()
    folders = [
        *os.environ.get("PATH", "").split(os.pathsep),
        str(home / ".local/bin"),
        str(home / "google-cloud-sdk/bin"),
        "/opt/homebrew/bin",
        "/usr/local/bin",
        "/snap/bin",
    ]
    names = [name]
    if sys.platform == "win32":
        # Never the bare name: Google puts a shell script `gcloud` next to gcloud.cmd.
        kinds = os.environ.get("PATHEXT") or ".COM;.EXE;.BAT;.CMD"
        names = [name + kind.lower() for kind in kinds.split(";") if kind]
    for folder in folders:
        if not Path(folder).is_absolute():  # on Windows also "/usr/local/bin", which names no drive
            continue
        for file in names:
            path = os.path.join(folder, file)
            if os.path.isfile(path) and os.access(path, os.X_OK):
                return path
    return None


def _program_env() -> dict[str, str]:
    """The user's environment without Freefall's own tokens, other model keys
    and the two clouds' tokens (a CLI is used only when its own is not set).
    The AWS_ACCESS_KEY_ID set stays: a Google credential file may need it."""
    keys = key_env_names()
    return {
        k: v
        for k, v in os.environ.items()
        if not k.startswith("FREEFALL_") and not k.endswith("_API_KEY") and k not in keys
    }


async def _stop(proc: asyncio.subprocess.Process) -> None:
    """Stop a CLI and every program it started. gcloud.cmd runs Python as a
    child, which would keep the output open, and this call waiting, for as long
    as it likes. So the wait after it has a limit too."""
    try:
        if sys.platform == "win32":
            # The tree first: it cannot be found once the launcher is gone.
            taskkill = os.path.join(os.environ.get("SystemRoot", r"C:\Windows"), "System32", "taskkill.exe")
            killer = await asyncio.create_subprocess_exec(
                *(taskkill, "/T", "/F", "/PID", str(proc.pid)),
                stdin=asyncio.subprocess.DEVNULL,
                stdout=asyncio.subprocess.DEVNULL,
                stderr=asyncio.subprocess.DEVNULL,
            )
            async with asyncio.timeout(STOP_WAIT_S):
                await killer.wait()
        else:
            os.killpg(proc.pid, signal.SIGKILL)
    except (OSError, TimeoutError):
        pass  # already gone, or stopped below
    try:
        # Kills the launcher if it still runs, and lets go of its output even if
        # a child still holds it. asyncio has no public way to do the second.
        proc._transport.close()
        async with asyncio.timeout(STOP_WAIT_S):
            await proc.wait()
    except (OSError, TimeoutError):
        pass


async def run_program(argv: list[str], advice: str) -> tuple[int, str, str]:
    """(exit code, standard output, scrubbed standard error) of a cloud CLI, or
    a ProviderError when it does not start or does not end."""
    name = Path(argv[0]).stem
    ended = False
    try:
        proc = await asyncio.create_subprocess_exec(
            *argv,
            stdin=asyncio.subprocess.DEVNULL,
            stdout=asyncio.subprocess.PIPE,
            stderr=asyncio.subprocess.PIPE,
            env=_program_env(),
            start_new_session=True,  # its own process group, for _stop
        )
    except OSError as exc:
        raise ProviderError(f"could not start {name}: {exc.strerror or type(exc).__name__}", advice=advice) from exc
    try:
        async with asyncio.timeout(CLI_TIMEOUT_S):
            out, err = await proc.communicate()
        ended = True
    except TimeoutError as exc:
        raise ProviderError(f"{name} did not answer within {CLI_TIMEOUT_S:.0f} s", advice=advice) from exc
    finally:
        # Not "has no exit code": a launcher can end and leave a child running.
        if not ended:
            await _stop(proc)
    said = " ".join(redact_provider_text(err.decode("utf-8", "replace")).split())
    return proc.returncode or 0, out.decode("utf-8", "replace").strip(), said


def _failed(what: str, said: str, advice: str) -> ProviderError:
    # Standard error only: standard output is where a credential would be.
    return ProviderError(what + (f": {said[:200]}" if said else ""), advice=advice)


# ----------------------------------------------------------------------- AWS
def _aws_env() -> AwsCredentials | None:
    names = ("AWS_ACCESS_KEY_ID", "AWS_SECRET_ACCESS_KEY", "AWS_SESSION_TOKEN")
    key, secret, token = (os.environ.get(name, "").strip() for name in names)
    return AwsCredentials(key, secret, token) if key and secret else None


async def aws_credentials() -> AwsCredentials:
    if found := _aws_env():
        return found
    key = ("aws", os.environ.get("AWS_PROFILE", ""))
    if found := _cached(key):
        return found
    aws = find_program("aws")
    if aws is None:
        raise ProviderError(
            "no AWS sign-in found (set AWS_BEARER_TOKEN_BEDROCK, or install AWS CLI version 2 and sign in)",
            advice=AWS_ADVICE,
        )
    code, out, said = await run_program([aws, "configure", "export-credentials", "--format", "process"], AWS_ADVICE)
    if code and "invalid choice" in said.lower():  # version 1 does not have the command
        raise ProviderError(
            "the AWS CLI on this computer is too old to share its sign-in: AWS CLI version 2 is needed",
            advice="Install AWS CLI version 2, or set AWS_BEARER_TOKEN_BEDROCK.",
        )
    if code:
        raise _failed("aws could not sign in", said, AWS_ADVICE)
    bad = ""
    try:
        data = json.loads(out)
        found = AwsCredentials(data["AccessKeyId"], data["SecretAccessKey"], data.get("SessionToken") or "")
        ends = (
            datetime.fromisoformat(data["Expiration"]).timestamp()
            if data.get("Expiration")
            else time.time() + EARLY_S + UNKNOWN_LIFETIME_S
        )
    except (ValueError, KeyError, TypeError, AttributeError) as exc:
        bad = type(exc).__name__
    if bad:
        # Raised out here: a JSON error keeps the text it was reading, a secret
        # here, and would stay in __context__.
        raise ProviderError(f"the AWS CLI sent credentials in an unknown form ({bad})", advice=AWS_ADVICE)
    _cache[key] = (found, ends)
    return found


def _env_region() -> str:
    return os.environ.get("AWS_REGION") or os.environ.get("AWS_DEFAULT_REGION") or ""


async def aws_region() -> str:
    """AWS_REGION, AWS_DEFAULT_REGION, else the region of the CLI's profile."""
    region = _env_region()
    if not region:
        key = ("aws-region", os.environ.get("AWS_PROFILE", ""))
        region = _cached(key) or ""
        if not region and (aws := find_program("aws")):
            advice = "Check AWS_PROFILE and your AWS CLI sign-in, or set AWS_REGION."
            code, region, said = await run_program([aws, "configure", "get", "region"], advice)
            if code and (code != 1 or said):  # 1 and no text: the profile names no region
                raise _failed("aws could not look up your region", said, advice)
            _cache[key] = (region, time.time() + EARLY_S + UNKNOWN_LIFETIME_S)
    return _checked_region(region)


def _checked_region(region: str) -> str:
    if not region:
        raise ProviderError("no AWS region (set AWS_REGION, for example us-east-1)", advice="Set AWS_REGION.")
    if not _REGION.fullmatch(region):
        raise ProviderError("AWS_REGION is not a region name (for example us-east-1)", advice="Set AWS_REGION.")
    return region


def sign_v4(
    method: str,
    url: str,
    headers: dict[str, str],
    body: bytes,
    creds: AwsCredentials,
    region: str,
    service: str,
    now: datetime | None = None,
) -> dict[str, str]:
    """`headers` plus an AWS Signature Version 4 over them and `body`, which
    must be sent byte for byte. `url` is already percent-encoded; like every
    AWS service but S3, the signature covers its path encoded once more."""
    stamp = (now or datetime.now(timezone.utc)).strftime("%Y%m%dT%H%M%SZ")
    parts = urlsplit(url)
    signed = {k.lower(): " ".join(v.split()) for k, v in headers.items()}
    signed["host"] = parts.netloc
    signed["x-amz-date"] = stamp
    if creds.token:
        signed["x-amz-security-token"] = creds.token
    names = ";".join(sorted(signed))
    query = sorted((quote(k, safe="-_.~"), quote(v, safe="-_.~")) for k, v in parse_qsl(parts.query, True))
    canonical = "\n".join(
        [
            method,
            quote(parts.path or "/", safe="/-_.~"),
            "&".join(f"{k}={v}" for k, v in query),
            *(f"{k}:{signed[k]}" for k in sorted(signed)),
            "",
            names,
            hashlib.sha256(body).hexdigest(),
        ]
    )
    scope = f"{stamp[:8]}/{region}/{service}/aws4_request"
    text = "\n".join(["AWS4-HMAC-SHA256", stamp, scope, hashlib.sha256(canonical.encode()).hexdigest()])
    key = b"AWS4" + creds.secret_key.encode()
    for part in (*scope.split("/"), text):
        key = hmac.new(key, part.encode(), hashlib.sha256).digest()
    signed["authorization"] = (
        f"AWS4-HMAC-SHA256 Credential={creds.access_key}/{scope}, SignedHeaders={names}, Signature={key.hex()}"
    )
    del signed["host"]  # httpx writes it, from the same URL
    return signed


# -------------------------------------------------------------- Google Cloud
def _adc_path() -> Path:
    if named := os.environ.get("GOOGLE_APPLICATION_CREDENTIALS"):
        return Path(named).expanduser()
    if folder := os.environ.get("CLOUDSDK_CONFIG"):
        base = Path(folder)
    elif sys.platform == "win32":
        base = Path(os.environ.get("APPDATA", "")) / "gcloud"
    else:
        base = Path.home() / ".config" / "gcloud"
    return base / "application_default_credentials.json"


def _adc() -> dict[str, Any]:
    """The credential file, or {} when there is none."""
    path = _adc_path()
    data, bad = None, ""
    try:
        data = json.loads(path.read_text(encoding="utf-8"))
    except FileNotFoundError:
        return {}
    except (OSError, ValueError) as exc:
        bad = type(exc).__name__
    if bad:
        # Raised out here: a JSON error keeps the whole file, which holds a
        # secret, and would stay in __context__.
        raise ProviderError(f"cannot read the Google credential file {path.name} ({bad})", advice=google_advice())
    return data if isinstance(data, dict) else {}


async def _google_exchange(form: dict[str, str]) -> tuple[str, float]:
    from ._http import client

    resp = await client("https://oauth2.googleapis.com").post(GOOGLE_TOKEN_URL, data=form)
    try:
        data = resp.json()
        if resp.status_code < 400:
            return str(data["access_token"]), time.time() + float(data.get("expires_in", 3600))
        why = str(data.get("error", ""))[:80]
    except (ValueError, KeyError, TypeError, AttributeError):
        why = "unreadable reply"
    raise ProviderError(
        f"Google refused the sign-in (HTTP {resp.status_code}{': ' + why if why else ''})",
        status=resp.status_code if resp.status_code >= 500 else None,
        advice=google_advice(),
    )


def _adc_stamp() -> str:
    """Changes when the user signs in to another account: the file is written again."""
    try:
        st = _adc_path().stat()
    except OSError:
        return ""
    return f"{st.st_mtime_ns} {st.st_size}"


async def google_token() -> str:
    key = ("google", str(_adc_path()), _adc_stamp())
    if found := _cached(key):
        return found
    adc = _adc()
    kind = adc.get("type")
    token, ends, bad = "", 0.0, ""
    try:
        if kind == "authorized_user":
            form = {k: str(adc[k]) for k in ("client_id", "client_secret", "refresh_token")}
            token, ends = await _google_exchange({**form, "grant_type": "refresh_token"})
        elif kind == "service_account":
            import jwt

            now = int(time.time())
            claims = {
                "iss": adc["client_email"],
                "scope": GOOGLE_SCOPE,
                "aud": GOOGLE_TOKEN_URL,
                "iat": now,
                "exp": now + 3600,
            }
            try:
                assertion = jwt.encode(
                    claims, adc["private_key"], "RS256", headers={"kid": adc.get("private_key_id", "")}
                )
            except jwt.PyJWTError:
                raise ValueError("private_key") from None
            token, ends = await _google_exchange(
                {"grant_type": "urn:ietf:params:oauth:grant-type:jwt-bearer", "assertion": assertion}
            )
        else:
            gcloud = find_program("gcloud")
            if gcloud is None:
                raise ProviderError(
                    "no Google Cloud sign-in found (install the gcloud CLI and run gcloud auth application-default login)",
                    advice=GOOGLE_ADVICE,
                )
            advice = google_advice()
            argv = [gcloud, "auth", "application-default", "print-access-token"]
            code, token, said = await run_program(argv, advice)
            if code:
                raise _failed("gcloud could not sign in", said, advice)
            if len(token.split()) != 1:
                raise ProviderError("gcloud sent no access token", advice=advice)
            ends = time.time() + EARLY_S + UNKNOWN_LIFETIME_S
    except (KeyError, ValueError, TypeError) as exc:
        bad = type(exc).__name__
    if bad:
        # A credential file with a part missing, or a private key that is not
        # one. Raised out here, as in _adc.
        raise ProviderError(
            f"the Google credential file {_adc_path().name} is not complete ({bad})", advice=google_advice()
        )
    _cache[key] = (token, ends)
    return token


def google_project() -> str:
    """The project that pays: a variable, else the one the credential file names."""
    project = (
        os.environ.get("GOOGLE_CLOUD_PROJECT")
        or os.environ.get("ANTHROPIC_VERTEX_PROJECT_ID")
        or os.environ.get("GCLOUD_PROJECT")
        or ""
    )
    if not project:
        adc = _adc()
        project = str(adc.get("quota_project_id") or adc.get("project_id") or "")
    if not _PROJECT.fullmatch(project):
        raise ProviderError(
            "no Google Cloud project (set GOOGLE_CLOUD_PROJECT to its ID)", advice="Set GOOGLE_CLOUD_PROJECT."
        )
    return project


def google_location() -> str:
    location = os.environ.get("GOOGLE_CLOUD_LOCATION") or os.environ.get("CLOUD_ML_REGION") or "global"
    if not _REGION.fullmatch(location):
        raise ProviderError(
            "GOOGLE_CLOUD_LOCATION is not a location name (for example global, us or europe-west1)",
            advice="Set GOOGLE_CLOUD_LOCATION.",
        )
    return location


# --------------------------------------------------------------------- ready
def ready(vendor: str) -> str | None:
    """What Freefall would sign in with, in words, or None: nothing is set up,
    or `vendor` is not a cloud account. Starts nothing and reads no secret."""
    if vendor == "bedrock":
        if _aws_env():
            return "AWS_ACCESS_KEY_ID"
        return "the AWS CLI" if find_program("aws") else None
    if vendor == "vertex":
        if _adc_path().is_file():
            return "your Google Cloud sign-in"
        return "the gcloud CLI" if find_program("gcloud") else None
    return None


def missing(vendor: str | None) -> str | None:
    """Why no request to this cloud account can work whatever the sign-in: no
    region or project. None when there is one, or only the AWS CLI can tell.
    Starts nothing; of the Google credential file, only the project is used."""
    try:
        if vendor == "bedrock" and (_env_region() or find_program("aws") is None):
            _checked_region(_env_region())
        elif vendor == "vertex":
            google_project()
            google_location()
    except ProviderError as exc:
        return str(exc)
    return None
