"""Shared test setup.

Windows: the brain's tests below do not pass on Windows yet. Each one is
skipped there by name, with the reason, so the Windows job stays required and
blocks every other test (never the whole job). Tracked in issue #63 (Windows
and Linux: help wanted) on the public repo. Fix the cause, then delete the line.
"""

from __future__ import annotations

import sys

import pytest

import loopback_pairs
from hang_guard import pytest_configure, pytest_enter_pdb, pytest_runtest_protocol, pytest_unconfigure

# A test that runs over 2 minutes (or its timeout_s mark) stops the run with
# every thread's traceback (tests/hang_guard.py).
__all__ = ["pytest_configure", "pytest_enter_pdb", "pytest_runtest_protocol", "pytest_unconfigure"]

# Windows: asyncio's loopback TCP pairs close with a reset, so thousands of
# event loops cannot use up the loopback ports (tests/loopback_pairs.py).
if sys.platform == "win32":
    loopback_pairs.install()


@pytest.fixture
def no_final_check(monkeypatch):
    """check_done off: for tests that script and count every step of something
    else. The check itself is tested in tests/test_check_done.py."""
    from freefall.brain import Brain

    monkeypatch.setattr(Brain, "_check_first", lambda *_: False)


ISSUE = "issue #63"

POSIX_UID = "the ChatGPT plan provider calls os.getuid, so it cannot run on Windows"
POSIX_MODES = "checks POSIX file modes (0700 folders, 0600 files); Windows uses ACLs"
TMP_PATH = "hard-codes /tmp, which Windows does not have"

WINDOWS_KNOWN_FAILURES: dict[str, str] = {
    # tests/test_chatgpt_provider.py
    "tests/test_chatgpt_provider.py::test_a_codex_that_cannot_turn_off_the_shell_is_refused": POSIX_UID,
    "tests/test_chatgpt_provider.py::test_a_hung_turn_times_out_and_is_interrupted": POSIX_UID,
    "tests/test_chatgpt_provider.py::test_app_server_must_prove_no_mcp_server_is_on": POSIX_UID,
    "tests/test_chatgpt_provider.py::test_codex_gets_a_trimmed_environment_and_no_api_keys": POSIX_UID,
    "tests/test_chatgpt_provider.py::test_codex_others_can_replace_is_refused": POSIX_UID,
    "tests/test_chatgpt_provider.py::test_doctor_reports_presence_and_sign_in_without_tokens": POSIX_UID,
    "tests/test_chatgpt_provider.py::test_find_codex_uses_trusted_folders_and_never_installs": POSIX_UID,
    "tests/test_chatgpt_provider.py::test_launch_argv_turns_off_tools_and_mcp_servers": POSIX_UID,
    "tests/test_chatgpt_provider.py::test_lines_written_as_text_still_go_to_the_parser": POSIX_UID,
    "tests/test_chatgpt_provider.py::test_login_status_runs_only_the_cli": POSIX_UID,
    "tests/test_chatgpt_provider.py::test_mcp_list_that_cannot_be_read_stops_the_launch": POSIX_UID,
    "tests/test_chatgpt_provider.py::test_one_codex_process_serves_many_turns": POSIX_UID,
    "tests/test_chatgpt_provider.py::test_open_a_new_safari_tab_reaches_a_dry_run_action_on_fixture_app": TMP_PATH,
    "tests/test_chatgpt_provider.py::test_plugin_servers_seen_without_the_disable_flags_would_break_the_launch": POSIX_UID,
    "tests/test_chatgpt_provider.py::test_relative_empty_and_current_folder_path_entries_never_run": "PATH lookup differs on Windows (the current folder and PATHEXT)",
    "tests/test_chatgpt_provider.py::test_shell_attempt_from_stub_fails_closed": POSIX_UID,
    "tests/test_chatgpt_provider.py::test_signed_out_codex_fails_with_the_sign_in_hint": POSIX_UID,
    "tests/test_chatgpt_provider.py::test_stub_process_round_trip_is_locked_down_on_the_wire": POSIX_UID,
    "tests/test_chatgpt_provider.py::test_usual_install_folders_win_over_earlier_path_folders": POSIX_UID,
    # tests/test_config_errors.py
    "tests/test_config_errors.py::test_explicit_config_expands_home": "Path.home() on Windows ignores the HOME the test sets",
    # tests/test_data_dir.py
    "tests/test_data_dir.py::test_brain_still_refuses_a_dir_others_could_write": POSIX_MODES,
    "tests/test_data_dir.py::test_brain_tightens_a_dir_others_could_only_read": POSIX_MODES,
    "tests/test_data_dir.py::test_task_store_creates_a_private_data_dir": POSIX_MODES,
    # tests/test_elements.py
    "tests/test_elements.py::test_element_command_reaches_the_client_with_its_table": TMP_PATH,
    "tests/test_elements.py::test_planner_gets_the_table_and_acts_by_id": TMP_PATH,
    "tests/test_elements.py::test_stale_element_result_replans_on_a_newer_frame": TMP_PATH,
    "tests/test_elements.py::test_tables_only_from_a_target_app_client": TMP_PATH,
    # tests/test_safety_tasks_capture.py
    "tests/test_safety_tasks_capture.py::test_run_logs_are_owner_only": POSIX_MODES,
}


def pytest_collection_modifyitems(config: pytest.Config, items: list[pytest.Item]) -> None:
    if sys.platform != "win32":
        return
    for item in items:
        reason = WINDOWS_KNOWN_FAILURES.get(item.nodeid.split("[", 1)[0].replace("\\", "/"))
        if reason:
            item.add_marker(pytest.mark.skip(reason=f"Windows: {reason} ({ISSUE})"))


# Tests may not depend on the OS that runs them through the brain's key names
# ("delete" is forward delete on Windows): a test that names a platform and
# presses keys sets the brain host to match first (brain_host.as_brain_host).


@pytest.fixture(autouse=True)
def _no_real_speech_models(tmp_path_factory: pytest.TempPathFactory, monkeypatch: pytest.MonkeyPatch):
    """Push to talk falls back to a speech model downloaded on this computer:
    tests never see the real models folder, or a developer's downloaded model
    would answer where the test expects an error. Tests that need one set
    FREEFALL_MODELS_DIR themselves."""
    monkeypatch.setenv("FREEFALL_MODELS_DIR", str(tmp_path_factory.mktemp("speech-models")))


@pytest.fixture(autouse=True)
def _typed_values_per_test():
    """Values a test typed are scrubbed from what the brain writes for the
    rest of the process (typed_text.py): each test starts with none, so one
    test's typed "Jev" does not change another's task titles."""
    from freefall import typed_text

    typed_text.forget_all()
    yield
    typed_text.forget_all()


@pytest.fixture(autouse=True)
def _acting_lock_per_test(tmp_path_factory: pytest.TempPathFactory, monkeypatch: pytest.MonkeyPatch):
    """A live brain takes the acting lock (safety/acting.py): each test gets
    its own, never the one in the real home folder."""
    from freefall.safety import acting

    path = tmp_path_factory.mktemp("acting") / acting.FILE_NAME
    monkeypatch.setattr(acting, "lock_path", lambda: path)


@pytest.fixture(autouse=True)
def _no_installed_freefall_app(tmp_path_factory: pytest.TempPathFactory, monkeypatch: pytest.MonkeyPatch):
    """`freefall doctor` looks for Freefall.app and its readiness.json: each test
    sees an empty home and no /Applications copy, never this computer's."""
    from freefall import app_status

    home = tmp_path_factory.mktemp("app-home")
    monkeypatch.setattr(app_status, "APP_PLACES", (home / "Applications/Freefall.app",))
    real_check = app_status.check
    monkeypatch.setattr(app_status, "check", lambda home_=None, now=None: real_check(home_ or home, now))


@pytest.fixture(autouse=True)
def _no_cloud_sign_in(tmp_path_factory: pytest.TempPathFactory, monkeypatch: pytest.MonkeyPatch):
    """`freefall doctor` looks for the AWS and gcloud CLIs and Google's credential
    file: a test never finds, or starts, the ones of this computer."""
    from freefall.providers import cloud_auth

    monkeypatch.setattr(cloud_auth, "find_program", lambda name: None)
    monkeypatch.setenv("CLOUDSDK_CONFIG", str(tmp_path_factory.mktemp("gcloud")))
    for name in ("GOOGLE_APPLICATION_CREDENTIALS", "AWS_ACCESS_KEY_ID", "AWS_SECRET_ACCESS_KEY", "AWS_SESSION_TOKEN"):
        monkeypatch.delenv(name, raising=False)
