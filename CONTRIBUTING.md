# Contributing

Thanks for helping. A few rules for working on this project.

## Setup

```bash
uv venv --python 3.12 .venv
uv pip install --python .venv/bin/python -e ".[dev]"
.venv/bin/python -m pytest
```

### Windows development

From the checkout in PowerShell:

```powershell
py -3.12 -m venv .venv
.\.venv\Scripts\python.exe -m pip install -e ".[dev]"
.\.venv\Scripts\python.exe -m pytest
```

Keep Win32 calls behind platform checks. Test event encoding with a fake dispatcher, use synthetic frames, and bind local test servers to loopback only. The Swift app builds on macOS only.

## The merge gate: `make ci`

Nothing merges unless `make ci` passes. CI runs the same targets, one job per
part, on every pull request (macOS and Linux; Windows runs the same pytest and
cargo commands). It stops at the first problem:

| Part | Target | What it checks |
| --- | --- | --- |
| Lint | `make ci-lint` | `ruff check`, `ruff format --check`, `cargo fmt --check`; mypy prints its error count (report only for now) |
| Schema | `make ci-schema` | the protocol schema is valid, its examples validate, the brain's frames match it |
| Python | `make ci-python` | every test, with line coverage at or above the floor in the Makefile (macOS) |
| Rust | `make ci-rust` | `cargo clippy -D warnings` (also for the Windows backends), every client test |
| Swift | `make ci-swift` | `swift build` and `swift test` (macOS only) |
| Security | `make ci-security` | gitleaks on the full history; pip-audit on every pin and lock; cargo-deny (advisories, licenses, crates.io only); actionlint, zizmor and the workflow policy; the leak scan |

`make fmt` formats Python and Rust and applies the safe lint fixes. The tools
are pinned and checksum-verified into `.tools/` by `scripts/ci/tools.sh`
(`make tools`); Rust is the pinned toolchain from rustup (`rustup toolchain
install 1.98.1 --component clippy,rustfmt` and `rustup target add
x86_64-pc-windows-msvc --toolchain 1.98.1`).

Run `make tools` to install the full set. Individual CI targets install only
their required binaries and share the same pinned Python tools environment
when needed. The standalone `make ci-leaks` and `make ci-conflicts` scans
use an existing project interpreter or Python 3.11+ on the path.
`make ci-workflows` checks the tool selection. To run just that check
offline, use `sh scripts/ci/test_tools.sh`.

Workflow policy (checked by `make ci-workflows`): no `pull_request_target`,
every action pinned by full commit SHA, a read-only token by default, a
timeout on every job, no `continue-on-error`. A test that cannot pass on
Windows yet is skipped by name in `tests/conftest.py` with its reason and
issue, never the whole job.

A test that runs over 2 minutes stops pytest with every thread's traceback
(`tests/hang_guard.py`), so a hang fails its job fast instead of at the job's
time limit. A test that needs longer says so with
`@pytest.mark.timeout_s(seconds)`; `FREEFALL_TEST_TIMEOUT_S=0` turns the limit
off for a debugger. Coverage (`make ci-python`) makes tests slower and CI
runners are slower still, so mark any test that takes over 40 s under
`make ci-python` (`--durations=40` lists them). On Windows each asyncio event loop opens
two loopback TCP ports, which stay taken for minutes after the loop closes:
in a test that makes many calls, share one loop (`asyncio.Runner`) rather
than an `asyncio.run` per call.
`tests/conftest.py` also makes those ports close at once on Windows
(`tests/loopback_pairs.py`).

## Speed and correctness without the model

`scripts/replay_model.py` records the model's answers in one real run and plays
them back as often as you like, without the model and without cost:

```bash
.venv/bin/python scripts/replay_model.py record anthropic .scratch/run.jsonl   # one real run
.venv/bin/python scripts/replay_model.py replay .scratch/run.jsonl --save .scratch/before.json
.venv/bin/python scripts/replay_model.py replay .scratch/run.jsonl --compare .scratch/before.json
```

Each prints the `FREEFALL_..._BASE_URL` to start Freefall with; Ctrl+C after the
run shows the report: total time, the model's share, and Freefall's own time per
step. Replay from the same screen, with the same task and model name. The
picture in each request is compared, and the replay stops at the first step
where the screen clearly differs (`--go-on` goes on). A small difference, such
as one line of text, is not noticed, so look at the result in the app too.
`--fast` leaves out the model's thinking time. Freefall itself can wait longer
per step then, so compare `--fast` only with `--fast`; its screen check is also
looser and can miss another page of much the same look. Problems are also kept
in `.scratch/replay_model.log`.

- **A recording is private.** It holds what the model typed and small grey
  pictures of the screen. Keep it in `.scratch/`, which git ignores.
- While recording, the screen still goes to the model's real address, also when
  Freefall says that all stays on this computer because it only sees 127.0.0.1.
- A replay needs no real key, but some providers want one set:
  `ANTHROPIC_API_KEY=replay` will do.
- `bedrock` and `vertex` need `--to`, for example
  `https://bedrock-runtime.us-east-1.amazonaws.com` or
  `https://aiplatform.googleapis.com/v1`. Record Bedrock with
  `AWS_BEARER_TOKEN_BEDROCK`: a request signed with AWS keys is refused, because
  the signature covers the address.
- After the first full screenshot, Freefall sends only what changed, and only
  full screenshots are compared. For a check on every step, record and replay
  with `FREEFALL_PICTURES=full`.
- Only requests to that one address are recorded. Set `FREEFALL_DECIDER=local` if
  your decision model is another company's. Live mode, OpenAI Realtime and the
  ChatGPT plan do not use plain HTTP requests and cannot be recorded.

## How we review contributions

Freefall can see your screen and act in your apps, and many people send
changes, so every change goes through the same steps:

- **Read by the maintainer.** Every change is reviewed by the maintainer
  before it lands (`.github/CODEOWNERS`).
- **Outside pull requests are ported, not merged as they are** (since 15
  December 2026; the first 16 were merged directly). When we take a change
  from an outside pull request, we write it into our own tree with its
  tests, name the pull request in the commit and add its author as a
  co-author (`Co-authored-by`), so you keep the credit.
- **The merge gate.** `make ci` must pass: lint, every test (offline, no
  real screen or input), and the security checks above (secret scan on the
  full history, known-vulnerability audit of every pinned dependency,
  license and source checks, workflow policy).
- **No filters, no questions of our own.** Freefall runs what the model
  writes. A change must not add a rule, word list, second model or question
  that comes between a line and its action. The only question is the one the
  model asks with `pu(question)`. Checks that an action can land (a stale
  element, an app that is gone, a key the user holds) are fine. Details:
  [SECURITY.md](SECURITY.md).

## Rules

1. **Tests stay offline.** No network, no real screen injection. Use `providers/fake.py`, `decide/fake.py`, `httpx.MockTransport` and synthetic frames.
2. **Dry-run stays the default.** Anything that injects input must go through `act/executor.py` and the kill switch.
3. **No vendor SDKs.** Provider adapters use httpx directly and follow `providers/base.py` (`create(model, config)`, set `self.timing`, never put keys in errors).
4. **No remote telemetry or analytics,** ever. Local JSONL only.
5. **Pin exact versions** for any new dependency and explain why it is needed.
6. **No secrets in code, tests, fixtures or git history.**

## Adding a provider

1. Add `src/freefall/providers/<vendor>.py` with `create(model, config) -> Provider`.
2. Register the vendor alias in `providers/__init__.py` (`VENDORS`).
3. Add a key env var default in `config.py` (`DEFAULT_KEY_ENVS`) and a base URL if needed.
4. Add a mocked streaming test in `tests/test_providers.py`.

## Adding a decider

Implement `decide/base.py`'s `Decider` protocol in `decide/<name>.py` with `create(spec_rest, config)`, register it in `decide/__init__.py`, and test it with a mocked transport.

## Windows and Linux clients

The Windows and Linux clients are Rust, in `clients/` (shared core plus one
crate per OS); every test runs on any OS with fake backends:
`make test-clients`. The wire protocol is `protocol/freefall-protocol.v1.json`;
change it first, then the brain and the clients (`make test-protocol`). Layout,
technology choice and the first tasks per OS: `clients/MONOREPO.md`.

## Style

Python 3.11+, type hints, small modules, plain docstrings that say why. Run `make ci` before sending a change.
