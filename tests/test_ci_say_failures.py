"""The CI helper that says on GitHub, without signing in, which test failed (scripts/ci/say_failures.py)."""

import subprocess
import sys
from pathlib import Path

SCRIPT = Path(__file__).resolve().parents[1] / "scripts/ci/say_failures.py"


def run(code: str) -> tuple[int, list[str], str]:
    r = subprocess.run([sys.executable, str(SCRIPT), sys.executable, "-c", code], capture_output=True, timeout=60)
    lines = r.stdout.decode("utf-8", "replace").splitlines()
    return r.returncode, [n for n in lines if n.startswith("::error")], "\n".join(lines)


def test_a_command_that_passes_leaves_no_note():
    code, notes, out = run("print('FAILED is only a word here')")
    assert code == 0 and notes == [] and "only a word" in out


def test_a_failed_command_keeps_its_exit_code_and_output_and_names_the_test():
    code, notes, out = run(
        "print('dots...'); print('FAILED tests/test_x.py::test_y - 100% wrong'); raise SystemExit(7)"
    )
    assert code == 7 and "dots..." in out
    assert notes == ["::error title=failed::FAILED tests/test_x.py::test_y - 100%25 wrong"]


def test_a_rust_panic_is_said_with_its_message_on_one_line():
    said = (
        "test a ... ok\nthread 'b' panicked at src/x.rs:3:\nassertion failed\n  left: 1\n right: 2\nplain\nmore\nelse"
    )
    _, notes, _ = run(f"print({said!r}); raise SystemExit(101)")
    assert len(notes) == 1 and "src/x.rs:3:%0Aassertion failed%0A  left: 1%0A right: 2" in notes[0]
    assert "test a ... ok" not in notes[0] and "else" not in notes[0]


def test_a_failure_nobody_recognises_still_says_the_end_of_the_output():
    _, notes, _ = run("print('x' * 50000); print('the last words'); raise SystemExit(1)")
    assert notes[0].endswith("the last words") and len(notes[0]) < 51_000


def test_every_failed_test_is_named_before_the_details():
    code = (
        "print('E   ' + 'x' * 60000); print('FAILED tests/a.py::one'); print('ERROR tests/b.py'); raise SystemExit(1)"
    )
    _, notes, _ = run(code)
    assert notes[0].startswith("::error title=failed::FAILED tests/a.py::one%0AERROR tests/b.py%0AE   xxx")
    assert len(notes[0]) < 51_000


def test_output_that_is_not_text_does_not_break_it():
    code, notes, _ = run(r"import sys; sys.stdout.buffer.write(b'FAILED \xff\xfe\n'); sys.exit(3)")
    assert code == 3 and len(notes) == 1


def test_no_command_is_an_error():
    assert subprocess.run([sys.executable, str(SCRIPT)], capture_output=True, timeout=60).returncode == 2


def test_a_test_that_hangs_is_named_by_where_it_was():
    """tests/hang_guard.py ends the run with every thread's traceback, and no summary."""
    hang = (
        "import faulthandler, time\n"
        "def test_that_hangs(): time.sleep(50)\n"
        "print('.....', flush=True); faulthandler.dump_traceback_later(0.2, exit=True)\n"
        "test_that_hangs()"
    )
    code, notes, _ = run(hang)
    assert code == 1 and len(notes) == 1
    assert "Timeout (0:00:00.2" in notes[0] and "in test_that_hangs" in notes[0]
