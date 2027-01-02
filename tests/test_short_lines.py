"""The short command form the planner is taught: `c 640 360`, `t hello`,
`p ctrls`. Each line becomes the long line the clients read; the model sees
its own line in the history."""

import asyncio

import pytest

from freefall.brain.prompt import build_context, system_prompt
from freefall.commands import MAX_TYPE_CHARS, Command, LineParser, Rejected, parse_all, parse_line
from freefall.types import Frame
from test_brain import make


class Table(dict):
    table = "t1"


ELEMENTS = Table(
    {3: {"role": "AXButton", "title": "Save"}, 7: {"role": "field", "title": "Name"}, 8: {"role": "AXTextField"}}
)


def cmd(line, **kw):
    p = parse_line(line, **kw)
    assert isinstance(p, Command), (line, p)
    return p


@pytest.mark.parametrize(
    "short, long",
    [
        ("c 640 360", "click 640 360"),
        ("c 640 360 r", "click 640 360 right"),
        ("c 640 360 m", "click 640 360 middle"),
        ("c 640 360 2", "double 640 360"),
        ("c 640 360 3", "click 640 360 x3"),
        ("c 640 360 r 2", "click 640 360 right x2"),
        ("c 640, 360", "click 640, 360"),
        ("c(640, 360)", "click 640 360"),
        ("m 1 2", "move 1 2"),
        ("d 1 2 3 4", "drag 1 2 3 4"),
        ("s 100 200 0 -300", "scroll 100 200 0 -300"),
        ("w 250", "wait 250"),
        ("i 1 2 30 40", "inspect 1 2 30 40"),
        ("h shift", "hold shift"),
        ("u shift", "release shift"),
        ("h mouse", "hold mouse"),
        ("h mouse right", "hold mouse right"),
        ("u mouse", "release mouse"),
        ("u all", "release all"),
        ("p return", "press return"),
        ("t hello there", 'type "hello there"'),
        ("o Text Editor", 'open "Text Editor"'),
        ("n total is 5", 'note "total is 5"'),
        ("- c 640 360", "click 640 360"),
        ("2. c 640 360", "click 640 360"),
        ("  `c 640 360`  ", "click 640 360"),
    ],
)
def test_a_short_line_is_its_long_line(short, long):
    a, b = cmd(short), cmd(long)
    assert (a.verb, a.args) == (b.verb, b.args)
    # What goes to the client reads back as the same command, in long words.
    again = cmd(a.raw)
    assert (again.verb, again.args) == (a.verb, a.args)
    assert a.raw.split()[0] in {"click", "double", "move", "drag", "scroll", "wait", "inspect", "hold", "release"} | {
        "press",
        "type",
        "open",
        "note",
    }


@pytest.mark.parametrize(
    "keys, combo",
    [
        ("altf", "option+f"),
        ("ctrls", "control+s"),
        ("ctrlshiftt", "control+shift+t"),
        ("altf4", "option+f4"),
        ("f5", "f5"),
        ("ctrl+s", "control+s"),
        ("ctrl + s", "control+s"),
        ("ctrl s", "control+s"),
        ("ctrl+shiftt", "control+shift+t"),
        ("CtrlS", "control+s"),
        ("cmdshift/", "cmd+shift+/"),
        ("commandc", "cmd+c"),
        ("ctrlaltdel", "control+option+forwarddelete"),
        # A key's own name comes before a modifier and a rest.
        ("shift", "shift"),
        ("escape", "escape"),
        ("end", "end"),
        ("rightalt", "rightoption"),
        ("ctrlshift", "control+shift"),
        ("optionleft", "option+left"),
        ("metab", "cmd+b"),
        ("shifttab", "shift+tab"),
        ("windown", "cmd+down"),
        ("ctrlend", "control+end"),
        # + is a key too.
        ("ctrl+", "control++"),
        ("ctrl++", "control++"),
        ("ctrl-", "control+-"),
        ("ctrl`", "control+backtick"),
        ("ctrl+`", "control+backtick"),
    ],
)
def test_glued_keys(keys, combo):
    p = cmd(f"p {keys}")
    assert p.raw == f"press {combo}" and p.args == cmd(f"press {combo}").args


@pytest.mark.parametrize("line", ["p shiftab", "p retrun", "p ctrlx1", "p down down", "p a b", "p +"])
def test_unknown_keys_are_an_error_not_prose(line):
    p = parse_line(line)
    assert isinstance(p, Rejected) and p.raw == line


@pytest.mark.parametrize(
    "text",
    [
        r'C:\new "x"',
        '"quoted"',
        "'single' and “curly” and `tick`",
        "ends in a backslash \\",
        "trailing spaces  ",
        "  leading spaces",
        " ",
        "naïve 東京 👩‍💻 e\u0301 \u202eabc",
        "c 640 360",
        "t again",
        'type "x"',
        "pu(really?)",
        "done",
        "#7 text",
        "<think>",
        "```",
        "a\tb",
        r"\n is two characters",
        "rm -rf /tmp/x; echo $?",
        "x" * MAX_TYPE_CHARS,
    ],
)
def test_t_types_the_rest_of_the_line_exactly(text):
    got = parse_all(f"t {text}\np return\n")
    assert [c.verb for c in got] == ["type", "press"]
    assert got[0].args["text"] == text and got[0].as_written == f"t {text}"
    assert cmd(got[0].raw).args["text"] == text  # the client reads this line
    # Windows line ends are not typed; neither are spaces before the command.
    assert parse_all(f"  t {text}\r\n")[0].args["text"] == text


@pytest.mark.parametrize("line", ["```t ls```", "``` t ls```", "```t ls", "`t ls`"])
def test_backticks_around_a_line_are_not_typed(line):
    assert [c.args["text"] for c in parse_all(line + "\n")] == ["ls"]


def test_curly_quotes_are_typed_as_written():
    field = {3: {"role": "AXTextField"}}
    assert cmd('type "it’s “new”"').args["text"] == "it’s “new”"
    assert cmd('type #3 "it’s “new”"', elements=field).args["text"] == "it’s “new”"
    assert cmd('`type "it’s"`').args["text"] == "it’s"
    # Around the text they stand for plain ones.
    assert cmd("type “it is”").args["text"] == "it is"
    assert cmd("type #3 “it is”", elements=field).args["text"] == "it is"
    assert cmd('type "it is”').args["text"] == "it is"


def test_t_with_nothing_or_too_much():
    for empty in ("t", "t "):
        p = parse_line(empty)
        assert isinstance(p, Rejected) and "t TEXT" in p.reason
    p = parse_line("t " + "x" * (MAX_TYPE_CHARS + 1))
    assert isinstance(p, Rejected) and p.raw == "t (2001 characters)" and "split" in p.reason


@pytest.mark.parametrize(
    "line",
    [
        "C 10 20",
        "T hello",
        "P return",
        "c is the speed of light",
        "c# is a language",
        "i think the page has loaded",
        "p is short for press",
        "s and d are keys",
        "u can see the total",
        "w stands for wait",
        "h is next",
        "i.e. the first row",
        "the t line",
        "o",
        "n",
        "c",
    ],
)
def test_prose_never_runs(line):
    assert parse_line(line) is None


@pytest.mark.parametrize(
    "line",
    [
        "c 10",
        "c 10 20 sideways",
        "c 5000 20",
        "c -5 20",
        "m 10",
        "m 10 20 30",
        "d 1 2 3",
        "s 100 200 300",
        "w 99999",
        "w 5 people",
        "i 1 2 0 0",
        "h hyperspace",
        "h ctrl shift",
        "c #3",
        "o " + "x" * 9000,
    ],
)
def test_a_command_that_does_not_fit_is_an_error_in_the_models_words(line):
    p = parse_line(line, width=1280, height=800)
    assert isinstance(p, Rejected) and p.raw == line


def test_c_with_an_element_presses_it_or_focuses_a_field():
    assert cmd("c #3", elements=ELEMENTS).raw == "press #3"
    for n in (7, 8):
        assert cmd(f"c #{n}", elements=ELEMENTS).raw == f"focus #{n}"
    assert isinstance(parse_line("c #99", elements=ELEMENTS), Rejected)
    assert isinstance(parse_line("c #3 r", elements=ELEMENTS), Rejected)


@pytest.mark.parametrize(
    "line, raw",
    [
        ("click 5 6 [left]", "click 5 6 left"),
        ("click 5 6 [right] [x2]", "click 5 6 right x2"),
        ("click 5 6 [left|right|middle] [xN]", "click 5 6"),
        ("c 5 6 [r]", "click 5 6 right"),
        ("hold mouse [left]", "hold mouse left"),
        ("hold mouse [left|right|middle]", "hold mouse"),
        ("press [ctrl+s]", "press ctrl+s"),
        ("press cmd[+l]", "press cmd+l"),
        ("press cmd+[", "press cmd+["),
        ("press ]", "press ]"),
    ],
)
def test_options_copied_with_their_brackets(line, raw):
    p = cmd(line)
    assert p.raw == raw and p.as_written == line


def test_paths_and_links_open_as_written():
    for name in (r"C:\new\table.txt", r"\\server\share", "~/Downloads", "https://example.com/?q=a b", "Bob’s files"):
        assert cmd(f"o {name}").args["text"] == name
        assert cmd(cmd(f"o {name}").raw).args["text"] == name
    assert cmd('o "Safari"').args["text"] == "Safari"
    assert cmd("done The total is 5 (up 2)").args["text"] == "The total is 5 (up 2)"
    assert cmd("say it's done").args["text"] == "it's done"


def test_short_lines_run_while_the_model_writes():
    p = LineParser(width=1280, height=800)
    assert p.feed("c 1") == []
    assert [c.raw for c in p.feed("0 20\nt he")] == ["click 10 20"]
    assert [c.args["text"] for c in p.feed("llo \n")] == ["hello "]
    assert p.feed("p ctr") == [] and p.feed("ls") == []
    assert [c.raw for c in p.flush()] == ["press control+s"]
    # A language tag after a fence is not a command.
    assert [c.verb for c in parse_all("```c\nc 1 2\n```")] == ["click"]


def test_the_history_shows_the_line_the_model_wrote():
    brain, provider, _, _ = make(['c 5 5\nt say "hi" \np ctrls\npress return\n', "done saved\n"])
    result = asyncio.run(brain.run("save it"))
    assert result.status == "done" and result.summary == "saved"
    assert [t.command for t in result.timings][:3] == ["click 5 5", 'type "say \\"hi\\" "', "press control+s"]
    text = provider.calls[1]["messages"][-1].content
    history = text.split("Confirmed commands:\n")[1].splitlines()
    assert history[:4] == [
        "c 5 5 (ok, simulated)",
        't say "hi"  (ok, simulated)',
        "p ctrls (ok, simulated)",
        "press return (ok, simulated)",
    ]


def test_a_refused_line_and_the_ones_after_it_are_quoted_as_written():
    brain, provider, backend, _ = make(["c 99999 1\nt abc\np return\n", "done stopped\n"])
    asyncio.run(brain.run("pay"))
    text = provider.calls[1]["messages"][-1].content
    assert "rejected 'c 99999 1': point 99999,1 outside screenshot" in text
    assert "did not run: 't abc'; 'p return'" in text and "Confirmed" not in text


# ------------------------------------------------------------------- prompt
def context(**kw):
    parts = dict(
        task="open it", frame=Frame(b"", 1280, 800, 3.0), turn=1, max_turns=9, held="none", confirmed=[], feedback=[]
    )
    return build_context(**{**parts, **kw})


def test_a_step_says_only_what_there_is_to_say():
    assert context(tasks_summary="#1 [active] open it") == "Task: open it\nScreenshot: 1280x800\nTurn 1 of 9."
    assert context(max_turns=0).endswith("\nTurn 1.")
    two = "#1 [active] open it\n#2 [queued] close it"
    assert two in context(tasks_summary=two)
    assert "#1 [active] another" in context(tasks_summary="#1 [active] another")
    brief = "check the totals\nthen [the] chart (2)"
    assert context(task=brief, tasks_summary=f"#12 [active] {brief}").count("chart") == 1
    assert "#13 [queued] x" in context(task=brief, tasks_summary=f"#12 [active] {brief}\n#13 [queued] x")
    full = context(held="shift", front_app="Fire\nfox", confirmed=["c 1 2 (ok)"], cursor_px=(1, 2))
    for line in ("Held down: shift", "App in front: Fire fox", "Confirmed commands:\nc 1 2 (ok)", "Cursor at: 1 2"):
        assert line in full


def test_the_element_notes_teach_lines_that_parse():
    text = system_prompt(platform="windows", elements=True)
    assert r"Inside them \\ is a backslash, \" a quote and \n a new line." in text
    assert cmd(r'type #7 "C:\\new\\temp \"x\""', elements=ELEMENTS).args["text"] == r'C:\new\temp "x"'
    for line in ('box #3 "Save"', 'circle #3 "Save"', 'arrow #3 "Save"', 'step 1 #3 "Save"', 'label #3 "Save"'):
        assert cmd(line, elements=ELEMENTS).args["el"] == 3


def test_every_row_of_the_prompt_is_a_command():
    values = {"X Y X Y": "1 2 3 4", "X Y DX DY": "1 2 0 300", "X Y W H": "1 2 30 40", "X Y R": "1 2 9", "X Y": "1 2"}
    for platform in ("macos", "windows", "linux"):
        text = system_prompt(platform=platform, app_client=True, elements=True)
        rows = [r.split(": ", 1)[1] for r in text.splitlines() if ": " in r and not r.startswith(("-", "X Y"))]
        rows.remove("what you write")
        assert len(rows) > 30
        for row in rows:
            for name, value in {**values, "step K": "step 1", "#N": "#3", "MS": "5", "ID": "1"}.items():
                row = row.replace(name, value)
            cmd(row, elements=ELEMENTS)
        assert "[" not in text and "|" not in text
