"""The one-line installer (install.sh served by the website).

Runs the real script against a fake release folder (file:// URL) with a good
hash, a bad hash and a missing entry. A bad or missing hash must fail and
install nothing. No network, no sudo, nothing outside tmp_path."""

import hashlib
import os
import plistlib
import re
import shutil
import subprocess
import sys
from pathlib import Path

import pytest

ROOT = Path(__file__).resolve().parent.parent
# Dev tree: the website source; exported tree: the website itself.
CANDIDATES = [ROOT / "scripts" / "public" / "site" / "install.sh", ROOT / "docs" / "install.sh"]
SCRIPT = next((p for p in CANDIDATES if p.exists()), None)
if SCRIPT is None:
    pytest.skip("install.sh not present", allow_module_level=True)

IS_MAC = sys.platform == "darwin" and shutil.which("hdiutil") is not None
DMG = "Freefall-macOS.dmg"
APPIMAGE = "Freefall-linux-x86_64.AppImage"
APPIMAGE_ARM = "Freefall-linux-aarch64.AppImage"
ENTRY = "ai.freefall.app.desktop"
MARK = "X-Freefall-Installed-By=install.sh"


def linux_only() -> None:
    """The Linux part of the installer: stand-in tools on PATH, links and a
    desktop entry, which the shell on a Windows runner does not have."""
    if sys.platform == "win32":
        pytest.skip("the Linux installer does not run on Windows")


def sha256(path: Path) -> str:
    return hashlib.sha256(path.read_bytes()).hexdigest()


def write_sums(release: Path, entries: dict[str, str]) -> None:
    (release / "SHA256SUMS").write_text("".join(f"{h}  {n}\n" for n, h in entries.items()), encoding="utf-8")


def run(tmp_path: Path, release: Path, dest: Path, **extra: str) -> subprocess.CompletedProcess:
    tmpdir = tmp_path / "t"
    tmpdir.mkdir(exist_ok=True)
    env = {
        "PATH": os.environ.get("PATH", "/usr/bin:/bin:/usr/sbin:/sbin"),
        "HOME": str(tmp_path / "home"),
        "TMPDIR": str(tmpdir),
        "FREEFALL_RELEASE_URL": release.as_uri(),
        "FREEFALL_INSTALL_DIR": str(dest),
        "FREEFALL_NO_OPEN": "1",
        **extra,
    }
    return subprocess.run(
        ["sh", str(SCRIPT)], env=env, cwd=tmp_path, capture_output=True, text=True, encoding="utf-8", timeout=120
    )


def entry_path(tmp_path: Path) -> Path:
    return tmp_path / "home" / ".local" / "share" / "applications" / ENTRY


def leftovers(tmp_path: Path) -> list[Path]:
    return list((tmp_path / "t").iterdir())


def mounted(tmp_path: Path) -> bool:
    """Is anything still mounted under the script's temp folder? (Checks mount
    points, not `hdiutil info`: macOS may attach a new DMG on its own to scan it.)"""
    table = subprocess.run(["mount"], capture_output=True, text=True).stdout
    t = tmp_path / "t"
    return str(t) in table or str(t.resolve()) in table


@pytest.fixture
def mac_release(tmp_path):
    """A release folder with a real DMG holding a tiny Freefall.app."""
    if not IS_MAC:
        pytest.skip("needs macOS hdiutil")
    src = tmp_path / "dmgroot"
    app = src / "Freefall.app" / "Contents"
    (app / "MacOS").mkdir(parents=True)
    (app / "Info.plist").write_bytes(
        plistlib.dumps(
            {"CFBundleIdentifier": "test.freefall.fake", "CFBundleExecutable": "Freefall", "CFBundleVersion": "9.9"}
        )
    )
    exe = app / "MacOS" / "Freefall"
    exe.write_text("#!/bin/sh\nexit 0\n", encoding="utf-8")
    exe.chmod(0o755)
    release = tmp_path / "release"
    release.mkdir()
    subprocess.run(
        [
            "hdiutil",
            "create",
            "-quiet",
            "-srcfolder",
            str(src),
            "-volname",
            "Freefall",
            "-format",
            "UDZO",
            "-ov",
            str(release / DMG),
        ],
        check=True,
        timeout=120,
    )
    yield release
    detach_images_under(tmp_path)


def detach_images_under(root: Path) -> None:
    """macOS sometimes attaches a freshly made DMG by itself (no mount point)
    to scan it. Detach any image of ours so the test leaves nothing behind."""
    out = subprocess.run(["hdiutil", "info", "-plist"], capture_output=True, timeout=30).stdout
    try:
        images = plistlib.loads(out).get("images", [])
    except Exception:
        return
    prefixes = (str(root), str(root.resolve()))
    for image in images:
        if str(image.get("image-path", "")).startswith(prefixes):
            devs = [e["dev-entry"] for e in image.get("system-entities", []) if "dev-entry" in e]
            if devs:
                subprocess.run(
                    ["hdiutil", "detach", "-force", "-quiet", min(devs, key=len)], capture_output=True, timeout=30
                )


@pytest.fixture
def linux_release(tmp_path):
    release = tmp_path / "release"
    release.mkdir()
    (release / APPIMAGE).write_bytes(b"\x7fELF fake appimage\n")
    return release


@pytest.fixture
def both_release(linux_release):
    """A release with an AppImage for each architecture."""
    linux_only()
    (linux_release / APPIMAGE_ARM).write_bytes(b"\x7fELF fake arm64 appimage\n")
    write_sums(linux_release, {n: sha256(linux_release / n) for n in (APPIMAGE, APPIMAGE_ARM)})
    return linux_release


def fake_tool(tmp_path: Path, name: str, body: str) -> str:
    """A PATH with a stand-in for one tool in front."""
    folder = tmp_path / "fakebin"
    folder.mkdir(exist_ok=True)
    (folder / name).write_text(f"#!/bin/sh\n{body}\n", encoding="utf-8")
    (folder / name).chmod(0o755)
    return f"{folder}{os.pathsep}{os.environ.get('PATH', '/usr/bin:/bin')}"


def test_shellcheck_clean():
    sc = shutil.which("shellcheck")
    if not sc:
        pytest.skip("shellcheck not installed")
    r = subprocess.run([sc, "-s", "sh", str(SCRIPT)], capture_output=True, text=True)
    assert r.returncode == 0, r.stdout + r.stderr


def test_script_runs_only_from_its_last_line():
    """A download cut short must run nothing: all work happens in main, called last."""
    lines = [ln for ln in SCRIPT.read_text(encoding="utf-8").splitlines() if ln.strip() and not ln.startswith("#")]
    assert lines[-1] == 'main "$@"'
    assert not [ln for ln in lines if "sudo" in ln.split("#")[0]]


def test_good_hash_installs_the_app(tmp_path, mac_release):
    write_sums(mac_release, {DMG: sha256(mac_release / DMG)})
    dest = tmp_path / "Apps"
    r = run(tmp_path, mac_release, dest)
    assert r.returncode == 0, r.stdout + r.stderr
    plist = dest / "Freefall.app" / "Contents" / "Info.plist"
    assert plistlib.loads(plist.read_bytes())["CFBundleVersion"] == "9.9"
    assert os.access(dest / "Freefall.app" / "Contents" / "MacOS" / "Freefall", os.X_OK)
    assert "Checksum OK" in r.stdout
    assert not (dest / ".Freefall.app.installing").exists()
    assert not mounted(tmp_path) and not leftovers(tmp_path)


def test_good_hash_replaces_an_older_install(tmp_path, mac_release):
    write_sums(mac_release, {DMG: sha256(mac_release / DMG).upper()})  # case of the hex does not matter
    dest = tmp_path / "Apps"
    (dest / "Freefall.app" / "old").mkdir(parents=True)
    r = run(tmp_path, mac_release, dest)
    assert r.returncode == 0, r.stdout + r.stderr
    assert not (dest / "Freefall.app" / "old").exists()
    assert (dest / "Freefall.app" / "Contents" / "Info.plist").exists()


@pytest.mark.parametrize("sums", ["bad", "missing", "malformed"])
def test_bad_or_missing_hash_installs_nothing(tmp_path, mac_release, sums):
    good = sha256(mac_release / DMG)
    if sums == "bad":
        write_sums(mac_release, {DMG: good[:-1] + ("0" if good[-1] != "0" else "1")})
    elif sums == "missing":
        write_sums(mac_release, {"Freefall-other.dmg": good})
    else:
        write_sums(mac_release, {DMG: good[:40]})
    dest = tmp_path / "Apps"
    r = run(tmp_path, mac_release, dest)
    assert r.returncode != 0
    assert "nothing was installed" in r.stderr
    assert not dest.exists() or not any(dest.iterdir())
    assert not mounted(tmp_path) and not leftovers(tmp_path)


def test_bad_hash_keeps_the_existing_install(tmp_path, mac_release):
    write_sums(mac_release, {DMG: "0" * 64})
    dest = tmp_path / "Apps"
    keep = dest / "Freefall.app" / "keep"
    keep.mkdir(parents=True)
    r = run(tmp_path, mac_release, dest)
    assert r.returncode != 0 and "checksum mismatch" in r.stderr
    assert keep.exists() and sorted(p.name for p in dest.iterdir()) == ["Freefall.app"]


def test_missing_release_fails(tmp_path):
    release = tmp_path / "empty"
    release.mkdir()
    dest = tmp_path / "Apps"
    r = run(tmp_path, release, dest, FREEFALL_OS="Linux", FREEFALL_ARCH="x86_64")
    assert r.returncode != 0 and "could not download" in r.stderr
    assert not dest.exists()


def test_linux_good_hash_installs_the_appimage(tmp_path, linux_release):
    linux_only()
    write_sums(linux_release, {APPIMAGE: sha256(linux_release / APPIMAGE)})
    dest = tmp_path / "bin"
    r = run(tmp_path, linux_release, dest, FREEFALL_OS="Linux", FREEFALL_ARCH="x86_64")
    assert r.returncode == 0, r.stdout + r.stderr
    installed = dest / "freefall"
    assert installed.read_bytes() == (linux_release / APPIMAGE).read_bytes()
    assert os.access(installed, os.X_OK)
    assert not leftovers(tmp_path)


def test_linux_bad_hash_installs_nothing(tmp_path, linux_release):
    write_sums(linux_release, {APPIMAGE: "f" * 64})
    dest = tmp_path / "bin"
    r = run(tmp_path, linux_release, dest, FREEFALL_OS="Linux", FREEFALL_ARCH="x86_64")
    assert r.returncode != 0 and "checksum mismatch" in r.stderr
    assert not (dest / "freefall").exists() and not leftovers(tmp_path)


@pytest.mark.parametrize(
    "arch, name", [("x86_64", APPIMAGE), ("amd64", APPIMAGE), ("aarch64", APPIMAGE_ARM), ("arm64", APPIMAGE_ARM)]
)
def test_linux_installs_the_appimage_for_this_machine(tmp_path, both_release, arch, name):
    dest = tmp_path / "bin"
    r = run(tmp_path, both_release, dest, FREEFALL_OS="Linux", FREEFALL_ARCH=arch)
    assert r.returncode == 0, r.stdout + r.stderr
    assert (dest / "freefall").read_bytes() == (both_release / name).read_bytes()
    assert [p.name for p in dest.iterdir()] == ["freefall"] and not leftovers(tmp_path)


@pytest.mark.parametrize("arch", ["riscv64", "armv7l", "i686", "aarch64_be", ""])
def test_linux_other_arch_is_refused(tmp_path, both_release, arch):
    # An empty override falls back to uname, so name the machine there.
    path = fake_tool(tmp_path, "uname", "echo ppc64le")
    r = run(tmp_path, both_release, tmp_path / "bin", FREEFALL_OS="Linux", FREEFALL_ARCH=arch, PATH=path)
    assert r.returncode != 0 and "x86_64 and aarch64" in r.stderr and (arch or "ppc64le") in r.stderr
    assert not (tmp_path / "bin").exists() and not leftovers(tmp_path)


@pytest.mark.parametrize("arch", ["x86_64", "aarch64"])
def test_linux_32_bit_system_on_a_64_bit_kernel_is_refused(tmp_path, both_release, arch):
    path = fake_tool(tmp_path, "getconf", '[ "$1" = LONG_BIT ] && echo 32')
    r = run(tmp_path, both_release, tmp_path / "bin", FREEFALL_OS="Linux", FREEFALL_ARCH=arch, PATH=path)
    assert r.returncode != 0 and "32-bit" in r.stderr
    assert not (tmp_path / "bin").exists()


def libc(tmp_path: Path, answer: str) -> str:
    """A getconf on PATH that is 64-bit and answers `answer` about glibc."""
    return fake_tool(tmp_path, "getconf", f'case "$1" in LONG_BIT) echo 64 ;; GNU_LIBC_VERSION) {answer} ;; esac')


@pytest.mark.parametrize("arch", ["x86_64", "aarch64"])
@pytest.mark.parametrize("version", ["2.38", "2.36", "2.4", "2.38.9000", "1.99", "2.0"])
def test_linux_an_older_glibc_is_refused_before_the_download(tmp_path, both_release, arch, version):
    path = libc(tmp_path, f"echo 'glibc {version}'")
    r = run(tmp_path, both_release, tmp_path / "bin", FREEFALL_OS="Linux", FREEFALL_ARCH=arch, PATH=path)
    assert r.returncode != 0
    assert "glibc 2.39 or newer" in r.stderr and version in r.stderr
    assert "Checksum" not in r.stdout and not (tmp_path / "bin").exists()


@pytest.mark.parametrize(
    "answer",
    ["echo 'glibc 2.39'", "echo 'glibc 2.41'", "echo 'glibc 2.100'", "echo 'glibc 3.0'", "echo 'glibc 2.39.9000'"]
    # Nothing to go by: another C library, or an answer that is no version.
    + ["exit 1", "echo undefined", "echo", "echo 'glibc 2'", "echo 'glibc x.y'"],
)
def test_linux_a_new_enough_or_unknown_glibc_installs(tmp_path, both_release, answer):
    path = libc(tmp_path, answer)
    r = run(tmp_path, both_release, tmp_path / "bin", FREEFALL_OS="Linux", FREEFALL_ARCH="x86_64", PATH=path)
    assert r.returncode == 0, r.stderr
    assert (tmp_path / "bin" / "freefall").exists()


def test_linux_without_getconf_still_installs(tmp_path, both_release):
    path = fake_tool(tmp_path, "getconf", "exit 127")
    r = run(tmp_path, both_release, tmp_path / "bin", FREEFALL_OS="Linux", FREEFALL_ARCH="aarch64", PATH=path)
    assert r.returncode == 0, r.stderr


@pytest.mark.parametrize("listed", [False, True])
def test_a_release_without_the_arm_file_keeps_the_existing_install(tmp_path, linux_release, listed):
    """v0.3.1 has no ARM AppImage: say so and change nothing. Also when
    SHA256SUMS names a file the release does not have."""
    linux_only()
    write_sums(
        linux_release, {APPIMAGE: sha256(linux_release / APPIMAGE), **({APPIMAGE_ARM: "a" * 64} if listed else {})}
    )
    dest = tmp_path / "bin"
    dest.mkdir()
    (dest / "freefall").write_bytes(b"old")
    r = run(tmp_path, linux_release, dest, FREEFALL_OS="Linux", FREEFALL_ARCH="aarch64")
    assert r.returncode != 0
    assert ("could not download" if listed else f"this release has no {APPIMAGE_ARM}") in r.stderr
    assert (dest / "freefall").read_bytes() == b"old"
    assert [p.name for p in dest.iterdir()] == ["freefall"]
    assert not entry_path(tmp_path).exists() and not leftovers(tmp_path)


def test_linux_replaces_an_existing_install_whole(tmp_path, both_release):
    """The new file is renamed into place: a running freefall keeps its own
    file, and a link is replaced, never written through."""
    dest = tmp_path / "bin"
    dest.mkdir()
    old = tmp_path / "old-build"
    old.write_bytes(b"old")
    (dest / "freefall").symlink_to(old)
    r = run(tmp_path, both_release, dest, FREEFALL_OS="Linux", FREEFALL_ARCH="aarch64")
    assert r.returncode == 0, r.stderr
    assert not (dest / "freefall").is_symlink() and old.read_bytes() == b"old"
    inode = (dest / "freefall").stat().st_ino
    with (dest / "freefall").open("rb") as running:
        assert run(tmp_path, both_release, dest, FREEFALL_OS="Linux", FREEFALL_ARCH="x86_64").returncode == 0
        assert running.read() == (both_release / APPIMAGE_ARM).read_bytes()
    assert (dest / "freefall").stat().st_ino != inode
    assert (dest / "freefall").read_bytes() == (both_release / APPIMAGE).read_bytes()


@pytest.mark.parametrize("tool", ["cp", "chmod", "mv"])
def test_linux_a_failed_write_keeps_the_existing_install(tmp_path, both_release, tool):
    """A full disk, or a stop part way: the old file stays and no copy is left."""
    dest = tmp_path / "bin"
    dest.mkdir()
    (dest / "freefall").write_bytes(b"old")
    body = 'for last; do :; done; printf half >"$last"; exit 1' if tool == "cp" else "exit 1"
    path = fake_tool(tmp_path, tool, body)
    r = run(tmp_path, both_release, dest, FREEFALL_OS="Linux", FREEFALL_ARCH="aarch64", PATH=path)
    assert r.returncode != 0 and "could not write" in r.stderr
    assert (dest / "freefall").read_bytes() == b"old"
    assert [p.name for p in dest.iterdir()] == ["freefall"] and not leftovers(tmp_path)


def test_linux_clears_a_copy_a_power_cut_left_but_not_a_fresh_one(tmp_path, both_release):
    dest = tmp_path / "bin"
    dest.mkdir()
    stale, fresh = dest / ".freefall.installing.AAAAAA", dest / ".freefall.installing.BBBBBB"
    stale.write_bytes(b"half")
    os.utime(stale, (1_700_000_000, 1_700_000_000))
    fresh.write_bytes(b"another install, running now")
    assert run(tmp_path, both_release, dest, FREEFALL_OS="Linux", FREEFALL_ARCH="aarch64").returncode == 0
    assert not stale.exists() and fresh.exists()


def test_linux_a_folder_named_freefall_is_refused(tmp_path, both_release):
    dest = tmp_path / "bin"
    (dest / "freefall").mkdir(parents=True)
    r = run(tmp_path, both_release, dest, FREEFALL_OS="Linux", FREEFALL_ARCH="aarch64")
    assert r.returncode != 0 and "is a folder" in r.stderr
    assert not list((dest / "freefall").iterdir())


# ------------------------------------------------- FREEFALL_REPO (forks)
def run_repo(tmp_path: Path, repo: str, **extra: str) -> tuple[subprocess.CompletedProcess, list[str]]:
    """Run with a curl that records its URLs and fails: nothing goes on the network."""
    linux_only()
    log = tmp_path / "curl.log"
    path = fake_tool(tmp_path, "curl", f'for a; do echo "$a" >>"{log}"; done; exit 22')
    env = {"PATH": path, "HOME": str(tmp_path / "home"), "TMPDIR": str(tmp_path), "FREEFALL_REPO": repo}
    env.update(FREEFALL_OS="Linux", FREEFALL_ARCH="aarch64", **extra)
    r = subprocess.run(["sh", str(SCRIPT)], env=env, capture_output=True, text=True, timeout=30)
    urls = [ln for ln in log.read_text(encoding="utf-8").splitlines() if "://" in ln] if log.exists() else []
    return r, urls


@pytest.mark.parametrize("repo", ["GitItGoing/freefall", "a/b", "o-w_n/re.po-1_x", "a" * 39 + "/" + "b" * 100])
def test_repo_override_downloads_from_that_repo(tmp_path, repo):
    r, urls = run_repo(tmp_path, repo)
    assert urls == [f"https://github.com/{repo}/releases/latest/download/SHA256SUMS"]
    assert f"Using the releases of {repo} (FREEFALL_REPO)" in r.stdout


@pytest.mark.parametrize(
    "repo",
    [
        "freefall",
        "/freefall",
        "owner/",
        "/",
        "a/b/c",
        "owner/..",
        "../freefall",
        "owner/.",
        "-owner/freefall",
        "https://github.com/owner/freefall",
        "owner/free fall",
        "owner/freefall?x=1",
        "owner/freefall#x",
        "owner/%2e%2e",
        "owner@example.com/freefall",
        "owner/freefall\nx",
        "$(touch pwned)/freefall",
        "\u00f6wner/freefall",
        " ",
        "a" * 40 + "/freefall",
        "owner/" + "b" * 101,
    ],
)
def test_a_malformed_repo_is_refused_before_any_download(tmp_path, repo):
    r, urls = run_repo(tmp_path, repo)
    assert r.returncode != 0 and "owner/name" in r.stderr
    assert urls == [] and not (tmp_path / "home").exists()


def test_an_empty_repo_is_the_default_and_a_mirror_wins(tmp_path):
    default = re.search(r"^REPO='(.+)'$", SCRIPT.read_text(encoding="utf-8"), re.M).group(1)
    if "{{" in default:
        pytest.skip("unrendered template")
    r, urls = run_repo(tmp_path, "")
    assert urls == [f"https://github.com/{default}/releases/latest/download/SHA256SUMS"]
    assert "FREEFALL_REPO" not in r.stdout
    (tmp_path / "curl.log").unlink()
    _, urls = run_repo(tmp_path, "owner/freefall", FREEFALL_RELEASE_URL="https://mirror.example/f/")
    assert urls == ["https://mirror.example/f/SHA256SUMS"]


# ------------------------------------------------- the desktop entry
def read_entry(path: Path) -> dict[str, str]:
    lines = [ln for ln in path.read_text(encoding="utf-8").splitlines() if ln and not ln.startswith("#")]
    assert lines[0] == "[Desktop Entry]"
    return dict(ln.split("=", 1) for ln in lines[1:])


def exec_program(value: str) -> str:
    """The program an Exec value names, read back as the desktop entry spec
    says: the key file's backslash escapes first, then the double quotes."""
    value = re.sub(r"\\(.)", lambda m: {"s": " ", "n": "\n", "t": "\t", "r": "\r"}.get(m[1], m[1]), value)
    m = re.fullmatch(r'"((?:[^"\\$`]|\\["\\$`])*)"', value)
    assert m, value
    assert "%" not in value
    return re.sub(r"\\(.)", r"\1", m[1])


def test_linux_installs_a_hidden_desktop_entry(tmp_path, both_release):
    dest = tmp_path / "bin"
    r = run(tmp_path, both_release, dest, FREEFALL_OS="Linux", FREEFALL_ARCH="aarch64")
    assert r.returncode == 0, r.stderr
    path = entry_path(tmp_path)
    entry = read_entry(path)
    assert entry["Type"] == "Application" and entry["Name"] == "Freefall" and entry["NoDisplay"] == "true"
    assert exec_program(entry["Exec"]) == str(dest / "freefall")
    assert MARK in path.read_text(encoding="utf-8").splitlines()
    assert path.stat().st_mode & 0o777 == 0o644
    assert [p.name for p in path.parent.iterdir()] == [ENTRY]


def test_the_entry_has_the_app_id_the_client_gives_the_portal():
    monitor = ROOT / "clients" / "linux" / "src" / "monitor.rs"
    if not monitor.exists():
        pytest.skip("no Linux client in this tree")
    app_id = re.search(r'DEFAULT_APP_ID: &str = "([^"]+)"', monitor.read_text(encoding="utf-8")).group(1)
    assert f"{app_id}.desktop" == ENTRY
    assert f"\nAPP_ID={app_id}\n" in SCRIPT.read_text(encoding="utf-8")


@pytest.mark.parametrize(
    "folder",
    ["with space", 'q"uote', "do$llar", "$(touch pwned)", "ba`ck`", "back\\slash", "it's", "a;b&c|d", "ünï", "\\n"],
)
def test_the_exec_path_survives_every_character(tmp_path, both_release, folder):
    dest = tmp_path / folder
    r = run(tmp_path, both_release, dest, FREEFALL_OS="Linux", FREEFALL_ARCH="aarch64")
    assert r.returncode == 0, r.stderr
    assert exec_program(read_entry(entry_path(tmp_path))["Exec"]) == str(dest / "freefall")
    assert not list(tmp_path.rglob("pwned"))


@pytest.mark.parametrize("folder", ["per%cent", "per%fcent", "eq=ual", "new\nExec=evil", "tab\tbed"])
def test_a_path_exec_cannot_hold_gets_no_entry_but_installs(tmp_path, both_release, folder):
    """GLib rejects "%%" in the program name, and the spec forbids "="."""
    dest = tmp_path / folder
    r = run(tmp_path, both_release, dest, FREEFALL_OS="Linux", FREEFALL_ARCH="aarch64")
    assert r.returncode == 0 and "no desktop entry" in r.stderr
    assert (dest / "freefall").exists() and not entry_path(tmp_path).exists()


def test_a_relative_install_folder_gets_an_absolute_exec(tmp_path, both_release):
    r = run(tmp_path, both_release, Path("rel/bin"), FREEFALL_OS="Linux", FREEFALL_ARCH="aarch64")
    assert r.returncode == 0, r.stderr
    program = Path(exec_program(read_entry(entry_path(tmp_path))["Exec"]))
    assert program.is_absolute() and program.samefile(tmp_path / "rel" / "bin" / "freefall")


def test_xdg_data_home_is_used_only_when_absolute(tmp_path, both_release):
    data = tmp_path / "xdg data"
    linux = {"FREEFALL_OS": "Linux", "FREEFALL_ARCH": "aarch64"}
    assert run(tmp_path, both_release, tmp_path / "bin", XDG_DATA_HOME=str(data), **linux).returncode == 0
    assert (data / "applications" / ENTRY).exists() and not entry_path(tmp_path).exists()
    for bad in ("relative/data", ""):
        assert run(tmp_path, both_release, tmp_path / "bin", XDG_DATA_HOME=bad, **linux).returncode == 0
        assert not (tmp_path / "relative").exists() and entry_path(tmp_path).exists()
        entry_path(tmp_path).unlink()


def test_a_second_install_updates_its_own_entry(tmp_path, both_release):
    linux = {"FREEFALL_OS": "Linux", "FREEFALL_ARCH": "aarch64"}
    assert run(tmp_path, both_release, tmp_path / "one", **linux).returncode == 0
    assert run(tmp_path, both_release, tmp_path / "two", **linux).returncode == 0
    assert exec_program(read_entry(entry_path(tmp_path))["Exec"]) == str(tmp_path / "two" / "freefall")


@pytest.mark.parametrize("off", ["0", "1"])
@pytest.mark.parametrize("kind", ["file", "near-mark", "link", "dangling", "folder"])
def test_an_entry_freefall_did_not_write_is_never_touched(tmp_path, both_release, kind, off):
    path = entry_path(tmp_path)
    path.parent.mkdir(parents=True)
    theirs = "[Desktop Entry]\nType=Application\nName=Mine\nExec=mine\n"
    target = tmp_path / "elsewhere.desktop"
    if kind == "file":
        path.write_text(theirs, encoding="utf-8")
    elif kind == "near-mark":  # the mark only counts as a whole line
        path.write_text(theirs + f"Comment=not {MARK}\n", encoding="utf-8")
    elif kind == "folder":
        path.mkdir()
    else:  # a link, even to a file with the mark, belongs to someone else
        if kind == "link":
            target.write_text(theirs + MARK + "\n", encoding="utf-8")
        path.symlink_to(target)
    before = path.read_text(encoding="utf-8") if path.is_file() else None
    r = run(
        tmp_path,
        both_release,
        tmp_path / "bin",
        FREEFALL_OS="Linux",
        FREEFALL_ARCH="aarch64",
        FREEFALL_NO_DESKTOP_ENTRY=off,
    )
    assert r.returncode == 0, r.stderr
    assert "did not write it" in r.stdout and (tmp_path / "bin" / "freefall").exists()
    assert path.is_symlink() == (kind in ("link", "dangling")) and path.is_dir() == (kind == "folder")
    if before is not None:
        assert path.read_text(encoding="utf-8") == before
    assert target.exists() == (kind == "link")
    assert [p.name for p in path.parent.iterdir()] == [ENTRY]


def test_no_desktop_entry_writes_none_and_removes_its_own(tmp_path, both_release):
    linux = {"FREEFALL_OS": "Linux", "FREEFALL_ARCH": "aarch64"}
    off = {**linux, "FREEFALL_NO_DESKTOP_ENTRY": "1"}
    assert run(tmp_path, both_release, tmp_path / "bin", **off).returncode == 0
    assert not (tmp_path / "home").exists()
    assert run(tmp_path, both_release, tmp_path / "bin", **linux).returncode == 0
    assert entry_path(tmp_path).exists()
    r = run(tmp_path, both_release, tmp_path / "bin", **off)
    assert r.returncode == 0 and "Removed" in r.stdout and not entry_path(tmp_path).exists()


def test_an_unwritable_applications_folder_does_not_fail_the_install(tmp_path, both_release):
    blocker = tmp_path / "home" / ".local" / "share"
    blocker.parent.mkdir(parents=True)
    blocker.write_text("a file where the folder should be", encoding="utf-8")
    r = run(tmp_path, both_release, tmp_path / "bin", FREEFALL_OS="Linux", FREEFALL_ARCH="aarch64")
    assert r.returncode == 0 and "could not write" in r.stderr
    assert (tmp_path / "bin" / "freefall").exists()


@pytest.mark.parametrize("home", [None, ""])
def test_without_a_home_folder_it_installs_and_writes_no_entry(tmp_path, both_release, home):
    env = {
        "PATH": os.environ.get("PATH", "/usr/bin:/bin"),
        "FREEFALL_RELEASE_URL": both_release.as_uri(),
        "FREEFALL_INSTALL_DIR": str(tmp_path / "bin"),
        "FREEFALL_OS": "Linux",
        "FREEFALL_ARCH": "aarch64",
        **({} if home is None else {"HOME": home}),
    }
    r = subprocess.run(["sh", str(SCRIPT)], env=env, cwd=tmp_path, capture_output=True, text=True, timeout=120)
    assert r.returncode == 0, r.stderr
    assert (tmp_path / "bin" / "freefall").exists() and "ai.freefall.app.desktop" not in r.stdout


def test_a_failed_install_writes_no_entry(tmp_path, both_release):
    write_sums(both_release, {APPIMAGE_ARM: "f" * 64})
    r = run(tmp_path, both_release, tmp_path / "bin", FREEFALL_OS="Linux", FREEFALL_ARCH="aarch64")
    assert r.returncode != 0 and "checksum mismatch" in r.stderr
    assert not (tmp_path / "home").exists()


def test_windows_prints_the_msi_link(tmp_path, linux_release):
    r = run(tmp_path, linux_release, tmp_path / "x", FREEFALL_OS="MINGW64_NT-10.0")
    assert r.returncode == 0
    assert linux_release.as_uri() + "/Freefall-windows-x64.msi" in r.stdout
    assert not (tmp_path / "x").exists()


def test_unrendered_template_refuses_to_guess_a_repo(tmp_path):
    if "{{REPO_SLUG}}" not in SCRIPT.read_text(encoding="utf-8"):
        pytest.skip("rendered copy")
    env = {"PATH": os.environ.get("PATH", ""), "HOME": str(tmp_path), "FREEFALL_OS": "Linux"}
    r = subprocess.run(["sh", str(SCRIPT)], env=env, capture_output=True, text=True, timeout=30)
    assert r.returncode != 0 and "unrendered template" in r.stderr
