"""Local shortcuts (find bar, back, forward, reload, new tab, undo), English
and Spanish: one key chord each, matched without a model. No TCP, model or real input."""

import asyncio

import pytest

from brain_host import as_brain_host
from test_instant import NoNetwork, ack, client, send, until

from freefall import instant

MAC = {
    "find": ("cmd", "f"),
    "back": ("cmd", "["),
    "forward": ("cmd", "]"),
    "reload": ("cmd", "r"),
    "new_tab": ("cmd", "t"),
    "undo": ("cmd", "z"),
}
OTHER = {
    "find": ("control", "f"),
    "back": ("alt", "left"),
    "forward": ("alt", "right"),
    "reload": ("control", "r"),
    "new_tab": ("control", "t"),
    "undo": ("control", "z"),
}

PHRASES = [
    ("Open the find bar.", "find"),
    ("find", "find"),
    ("Find on this page", "find"),
    ("search this page", "find"),
    ("show find", "find"),
    ("Abre la barra de búsqueda", "find"),
    ("abre la barra de busqueda", "find"),  # no accent
    ("buscar en esta página", "find"),
    ("Go back", "back"),
    ("back", "back"),
    ("Atrás", "back"),
    ("atras", "back"),
    ("volver atrás", "back"),
    ("go forward", "forward"),
    ("adelante", "forward"),
    ("Reload the page", "reload"),
    ("refresh", "reload"),
    ("Recarga la página", "reload"),
    ("actualizar", "reload"),
    ("New tab", "new_tab"),
    ("open a new tab", "new_tab"),
    ("Nueva pestaña", "new_tab"),
    ("abre una nueva pestana", "new_tab"),
    ("undo", "undo"),
    ("Undo that, please", "undo"),
    ("Deshacer", "undo"),
    ("¡Deshaz eso!", None),  # imperative "deshaz" is not in the list: the model decides
]


@pytest.mark.parametrize("text, name", PHRASES)
def test_shortcut_phrases_map_to_one_chord_per_platform(text, name):
    # In a browser (all but undo match only there: test_instant_browser_only).
    mac = instant.match(text, platform="macos", app="Safari")
    win = instant.match(text, platform="windows", app="chrome.exe")
    if name is None:
        assert mac is None and win is None
        return
    assert mac is not None and mac.kind == "press" and mac.keys == MAC[name], text
    assert win is not None and win.kind == "press" and win.keys == OTHER[name], text
    assert instant.match(text, platform="linux", app="Firefox").keys == OTHER[name]


@pytest.mark.parametrize(
    "text",
    [
        "find Jev on this page",  # text to search for: the model types it into a field it checked
        "find the cheapest flight to Lisbon",
        "go back to the inbox",
        "go back and close it",
        "undo the last three edits",
        "forward",  # could mean forwarding an email
        "forward this to Anna",
        "reload the app",
        "new tab with gmail",
        '"undo"',  # quoted: words to act on, never a shortcut
        "search 'this page'",
        "“go back”",
        "¿Puedes volver atrás?",
        "busca Jev en esta página",
    ],
)
def test_ambiguous_quoted_or_longer_requests_go_to_the_model(text):
    assert instant.match(text, platform="macos", app="Safari") is None


def test_spoken_find_runs_with_no_model(monkeypatch):
    """The done check: "Open the find bar" posts `press cmd+f`, with no model
    built and no network."""
    as_brain_host(monkeypatch, "macos")
    net = NoNetwork(monkeypatch)

    async def run():
        async with client("background") as (ws, s):
            await send(ws, "client.state", held=[], frontmost_app="Safari")
            await send(ws, "input.text.append", text="Open the find bar.")
            c = (await until(ws, "computer.commands"))["cmds"][0]
            assert c["line"] == "press cmd+f" and c["mode"] == "background"
            await ack(ws, c)
            assert (await until(ws, "task.updated", state="done"))["title"] == "Open the find bar."
            await asyncio.wait_for(s.job, 1)

    asyncio.run(run())
    assert net.calls == []


@pytest.mark.parametrize(
    "text, name",
    [
        ("Atrás", "back"),
        ("Nueva pestaña", "new_tab"),
        ("buscar en esta página", "find"),
        ("Recarga la página", "reload"),
    ],
)
def test_decomposed_accent_forms_match_too(text, name):
    """Dictation and some keyboards emit NFD (a + combining accent); the
    NFC-only phrase regexes must still match it (public #1170, Jackzigen)."""
    import unicodedata

    decomposed = unicodedata.normalize("NFD", text)
    assert decomposed != text
    mac = instant.match(decomposed, platform="macos", app="Safari")
    assert mac is not None and mac.kind == "press" and mac.keys == MAC[name], text


@pytest.mark.parametrize("body", ["Ω", "R = 4.7 kΩ", "atrás"])
def test_typed_text_is_not_normalised(body):
    """Only the copy matched against the shortcut phrases is normalised: the
    text that gets typed stays as sent. NFC turns the Ohm sign (U+2126) into
    Greek capital omega (U+03A9) and composes "a" + U+0301; neither may change."""
    import unicodedata

    assert unicodedata.normalize("NFC", body) != body
    for text in (f"type {body}", f'type "{body}"'):
        got = instant.match(text, platform="macos", app="Safari")
        assert got is not None and got.kind == "type", text
        assert got.text == body, (text, got.text)
