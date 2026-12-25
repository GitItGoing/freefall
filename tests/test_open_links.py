"""`open` takes any app, path or link as it is written. No browser, mail app or provider is run."""

import asyncio

import pytest

from freefall import instant
from freefall.commands import Command, parse_line, quote
from test_brain import make
from test_instant import ack, client, send, until


@pytest.mark.parametrize("address", ["file:///tmp/test", "ftp://example.org", "custom:abc", "mailto:missing"])
def test_a_link_of_any_scheme_opens_as_it_is(address):
    assert parse_line("open " + quote(address)).args["text"] == address
    assert instant.plan(instant.match("open " + address), 640, 400) == ["open " + quote(address)]


@pytest.mark.parametrize(
    "path",
    [
        "~/Downloads/setup.exe",
        r"~\Downloads\setup.msi",
        r"C:\new\table.txt",
        r"\\server\share",
        "//server/share",
        "https://example.org/a b?q=%zz",
        r"~\Documents\notes.txt",
        "~/Downloads",
        "~",
    ],
)
def test_a_path_reaches_the_client_as_it_is(path):
    command = parse_line("open " + quote(path))
    assert isinstance(command, Command) and command.args["text"] == path


def test_app_folder_and_longer_tasks_keep_their_meaning():
    for name in ["Safari.app", "com.apple.Safari", "README.md", "Downloads", "~/example.com", "/tmp/example.org"]:
        assert instant.match("open " + name).text == name
    assert instant.match("open example.com and find the docs") is None


def test_sentence_punctuation_only_leaves_a_bare_domain():
    # Quoted addresses are exact, and a path may really end in punctuation.
    assert instant.match('open "example.com."') is None
    assert instant.match("open example.com/path.").text == "https://example.com/path."
    # Local names keep their meaning with a dictated full stop.
    assert instant.match("open Safari.app.").text == "Safari.app"
    assert instant.match("open Notes.").text == "Notes"


def test_open_with_a_full_stop_follows_the_lead_rule():
    # The release lead's rule for public #923: an app name always wins first;
    # the URL fallback needs a host with a real TLD after stripping one
    # trailing period, and opens https only.
    assert instant.match("Open Notes.").text == "Notes"
    assert instant.match("open Notes.app.").text == "Notes.app"
    assert instant.match("open com.apple.Notes.").text == "com.apple.Notes"
    assert instant.match("open Amazon.com.").text == "https://Amazon.com"
    assert instant.match("open news.bbc.co.uk.").text == "https://news.bbc.co.uk"
    # Only one period comes off, and only a period.
    assert not instant.match("open Amazon.com..").text.startswith("https://")
    assert not instant.match("open example.com!").text.startswith("https://")
    # A name without a real TLD stays a name for the client to resolve.
    for name in ["budget.csv", "notes.notatld", "photo.heic"]:
        assert instant.match(f"open {name}.").text == name
        assert instant.match(f"open {name}").text == name
    # An explicit http link is never upgraded or stripped.
    assert instant.match("open http://example.com.").text == "http://example.com."


def test_tld_list_is_the_iana_root_zone():
    from freefall.tlds import TLDS

    assert {"com", "org", "io", "uk", "de", "dev", "app"} <= TLDS
    assert not {"csv", "notatld", "heic", "local", "localhost"} & TLDS
    assert all(t.isascii() and t.isalpha() and t.islower() for t in TLDS)
    assert len(TLDS) > 1000


def test_url_is_not_compared_to_the_frontmost_app_name():
    brain, _, backend, _ = make('open "https://example.org"\ndone "opened"\n', dry_run=False)
    brain.frontmost_app = lambda: "Safari"
    result = asyncio.run(brain.run("show the site"))
    assert result.timings[0].command == 'open "https://example.org"'
    assert result.status == "done"
    assert not backend.posted


def test_wire_opens_any_scheme_without_a_planner():
    async def run():
        async with client("dry-run", decider="local") as (ws, session):
            for said, link in [("example.com", "https://example.com"), ("custom:unknown", "custom:unknown")]:
                await send(ws, "input.text.append", text=f"open {said}")
                command = (await until(ws, "computer.commands"))["cmds"][0]
                assert command["line"] == f'open "{link}"' and command["mode"] == "dry-run"
                await ack(ws, command)
                await asyncio.wait_for(session.job, 2)

    asyncio.run(asyncio.wait_for(run(), 6))
