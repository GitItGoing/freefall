# Freefall clients for Windows and Linux

Rust workspace: `core` (shared, OS-neutral), `windows`, `linux`. The macOS
client is the Swift package in `app/` (moving to `clients/macos/`). Layout,
technology choice and first tasks: `MONOREPO.md`.

```
make test-clients       # every Rust test, plus end-to-end runs against the real brain with the fake model
make test-windows       # Windows crate only
make check-windows      # type-check the real Windows backends from any OS (needs the msvc target in rustup)
make test-linux         # Linux crate only
make check-linux        # type-check the Linux backends for x86_64 Linux from any OS (rustup target)
make e2e-linux          # Linux only: real backends against Xvfb, at-spi2-core and GTK windows
make appimage-linux     # Linux x86_64 or aarch64: AppImage for this machine with the bundled brain (the release workflow builds the published ones)
make build-clients      # release binaries
```

The Windows client's real backends, its fixture app, end-to-end test and MSI
packaging: `windows/README.md`.

Every test runs on any OS: the OS seams (`core/src/backend.rs`: capture,
accessibility, input, process identity) have fakes (`core/src/fakes.rs`) that
never capture the real screen or touch the real pointer or keyboard. The
end-to-end tests start the brain with the scripted fake model
(`scripts/fake_brain.py`, loopback only, no key) when `FREEFALL_PYTHON` points
at a Python with the brain installed; `make test-clients` sets it.

Try a client against a local brain, with the fakes:

```
cargo run --manifest-path clients/Cargo.toml -p freefall-linux -- --fake --text "show me a dry run"
```

Modes: dry-run (the default), background (needs `--private`: it acts only on
the bound app), guide (explain, point and draw; the client refuses every
acting command itself) and drive (the real mouse and keyboard: Linux only,
after a typed yes on every run; the Windows client refuses it).

The clients run what the model writes. Nothing is filtered or checked first.
The only question is one the model asks with `pu(question)`: the Linux client
shows it as a desktop notification, or in the terminal when the desktop has no
notifications with buttons; the Windows client asks in the terminal. Esc twice
stops everything; "Stop on any desktop" below has the other ways.

## Linux client

The box (`linux/box/freefall_box.py`, started by `AppRun box`) is the window a
user types into. It keeps one brain running and starts `freefall-linux --panel
--mode drive --text TASK` for each task, and talks to it in JSON lines over its
input and output (`linux/src/panel.rs`). It is off the screen whenever the
client takes pictures or acts. It runs on the system's Python with GTK 3; on
Wayland it runs through Xwayland, which has not been tried yet.

```
freefall-linux [--brain URL] [--text TEXT] [--mode dry-run|background|guide|drive]
               [--private NAME|pid:N] [--max-width N]
freefall-linux stop     stop the running client (see "Stop on any desktop")
freefall-linux add "..."  add to the task while it runs (see "Add to a running task")
```

Screenshots are scaled down by a whole factor to at most 1920 px wide.
`--max-width N` (320 to 7680) sets another cap. A vision model on this
computer (Ollama, LM Studio, vLLM) can take over a minute to read a 1920 px
screenshot on a small GPU or the CPU; `--max-width 1280` sends 960 px on a
1920-wide screen and answers much sooner (public #1225). The brain gives a
model server on this computer up to 300 s per read, and a timeout with one
names this flag.

| Part | X11 | Wayland |
|---|---|---|
| Full screen (default) | root window, RandR monitors | ScreenCast portal, monitor source, PipeWire (`pipewire` feature) |
| Private mode (fail closed) | the target's own window pixmaps (Composite) on a black frame; windows by `_NET_WM_PID` plus /proc start time; a window shows only after Damage reports the app redrew all of it since its pixmap was made (first redirect, map, resize), and since any window last moved, came or went while it waited. An app that sets no `_NET_WM_PID` (older Tk and Xt programs) is never shown | ScreenCast portal, window source (the compositor streams that one window) |
| Password manager windows (desktop apps) | the visible part blacked out of every frame, full screen and Private mode, by /proc name, executable or WM_CLASS, and the KDE wallet daemon's "KDE Wallet" and Seahorse's "Passwords and Keys" by exact WM_NAME (`privacy::is_password_manager`); a managed, non-32-bit window above covers it (`privacy::visible_vaults`); the list is read before and after each grab; `--show-password-managers` turns it off | not hidden: the portal hands over finished frames and lists no windows |
| Accessibility | Private mode: AT-SPI over zbus, only connections whose pid (and start time) is the target, checked again for every bus name met while walking; password text never read (listed by role and frame only). Full-screen runs never touch AT-SPI | same |
| Background mode | AT-SPI Action (a press-like action only, never "action 0"), EditableText, Component.GrabFocus; pointer and keyboard untouched; coordinate input refused | same |
| Drive mode | XTest (refused while the user holds a modifier); a click, a scroll or a key takes over during the whole task, moving the mouse alone only while a line runs. With `--private`, a key is sent only while the app is in front and has the keyboard | RemoteDesktop portal; using the mouse or keyboard does not stop it; refused with `--private` |
| The model's questions (`pu(question)`) | desktop notification with Yes and No, else the terminal; the answer gives the keyboard back to the window that had it | same, but no program may bring a window forward |
| Esc twice | XInput2 raw events; what drive mode itself presses through XTest is tagged as the agent's, other XTest input (x11vnc, Barrier, an on-screen keyboard) is the user's | GlobalShortcuts portal stop shortcut (default Super+Esc, on GNOME Ctrl+Super+Esc because GNOME keeps Super+Esc for itself), stops everything at once; counts only when the compositor reports the keys it bound |
| Stop on any desktop | `freefall-linux stop`, or `kill -USR1 <pid>` | same |

### Drive mode

`--mode drive` uses the real mouse and keyboard in any app. It asks for a
typed `yes` on every run (`--yes` does not cover it), and works only with a
brain that this launch started, as the AppImage does, or one whose own config
sets `drive_allowed`. On Wayland the desktop asks what to share before that
question: turn on "Allow Remote Interaction" (GNOME's name for it) before you
share, or only the screen is shared and the run ends. Hyprland and Sway have
no RemoteDesktop portal, so drive needs an X11 session there.

- After that yes, Freefall does what the model writes and asks nothing on its
  own: not for passwords, payments, shell commands, sending, deleting or
  closing. The only question is one the model asks with `pu(question)`, a
  desktop notification with the model's words. Without notification buttons it
  comes up in the terminal instead: type y or n. Only Yes means yes: No,
  closing it, no answer within an hour, or nowhere to ask all mean no. The lines
  after the question wait for the answer. A Yes within half a second of it
  appearing shows the question again.
- Text: on X11 a character that the keyboard layout lacks is typed with a
  spare key. On Wayland the desktop types only what the layout has, accent keys
  included. The client reads the layout from Xwayland and refuses a text with
  any other character (an emoji, a curly quote, another alphabet) before it
  types any of it. The model is told and can try another way. Two cases it
  can not see: without Xwayland, and with several layouts set up while the one
  in use is not the text's, such characters are missing from the text.
- After a click, the next key or click waits until the app has drawn something
  (on X11, at least 30 and at most 150 ms after the click) or 60 ms (on
  Wayland). Otherwise a web page can get the first letters before the click,
  and they are lost. Time that has passed anyway counts.
- Most lines that the client refuses go back to the model with the reason, and
  the task goes on. It ends when a third one in a row is refused, and at once
  when the app does not answer and nobody can tell what the line did.
- `open "Name"` opens what the desktop's app menu lists, the usual folders of
  the home folder, a path (`/...`, `~/...`), or a link of any kind. On X11 an
  app that runs already comes to the front; on Wayland it may open a second
  window.
- A drive run ends after 30 minutes; the time a question is open does not
  count. There is no step limit. Set `FREEFALL_MAX_SECONDS` for the brain to
  change the time, `FREEFALL_MAX_TURNS` to add a step limit, and `--seconds`
  for the client, which stops after 31 minutes on its own.

### Add to a running task

`freefall-linux add "only with a washer"` (`Freefall.AppImage add ...`, or
`freefall add ...` with the one-line install) adds to the running task, from
another terminal or over ssh. The model reads it with its next step, the final
check covers it, and a task that was just about to end goes on. A reply already
on its way still runs.

In drive mode on X11, typing that command on the same desktop takes over, like
any key. The client then lets go, sends no more pictures, and waits 10 minutes:
the message goes on with the same task, and with the model's own notes. `freefall add
"go on"` is enough. Ctrl+C, Esc twice or `stop` end it instead, and a new run
can start only then; after Esc it does not wait.

One message holds up to 4000 characters. Each is a file of its own in
`~/.freefall/add` (folder 0700, file 0600, links refused), which exists only
while a client runs; what an earlier run left is never read. The command says
when no client took the message.

### What stops a run

Ctrl+C, `kill` and closing the terminal stop a run too, and let go of any key
or button it holds (a run started with `nohup` outlives the terminal).

If the Wayland stop shortcut is removed or loses its keys, its session
closes, or the portal ends or restarts, the client prints why and stops the
run. Changing the shortcut to other keys keeps it working.

Every run prints at its start which stops are active, for example
`stop: press the stop shortcut (Super+Escape); or run freefall-linux stop ...;
or run kill -USR1 4242`, and, on its own line, why one that usually works is
missing (`stop: not available: the stop shortcut: ...`, with the portal's
own words). The sharing line after the yes names the same ones.

`freefall-linux stop` (`Freefall.AppImage stop`, or `freefall stop` with the
one-line install) creates `~/.freefall/stop` (always as a new file, mode
0600, so a link put there is refused, never followed; `~/.freefall` is made
or tightened to 0700). A running client checks for it
every 100 ms, removes it and stops everything at once, like Esc twice. It
needs nothing from the desktop, so it works where the stop shortcut can not
be bound (public #820, #2297, #2417, #2392): GNOME before 48 (no
GlobalShortcuts portal), GNOME without an installed `.desktop` file for the
app id ("An app id is required"), and Hyprland, which ignores the proposed
keys and binds none. To stop with one key there, add a custom shortcut in
the desktop's own keyboard settings that runs `freefall-linux stop` (GNOME:
Settings > Keyboard > Custom Shortcuts; Hyprland: `bind = SUPER SHIFT,
Escape, exec, freefall stop`; use the full path of the AppImage or of
`freefall-linux` when it is not on the desktop's PATH), or run it from
another terminal. SIGUSR1 to the
client's process id (printed at start) does the same. A stop file left from
before a run is removed when the run starts, so it never stops a new run.
Ctrl+C in the client's terminal also ends the run. Esc twice on X11 and the
stop shortcut on Wayland keep working as before, next to it, and if any of
these watchers ends, the run stops. If the client loses permission to check
the stop file or a directory blocks its path, it prints the error and stops
the run. The Linux client sends no voice, so a spoken stop word does not
apply to it.

Background mode needs at least one working stop (Esc twice, a bound stop
shortcut, or the stop file): without any, only dry-run and guide run, and
the refusal names each reason.
Portal calls time out (10 s for a call, 120 s for a dialog answer). The
screen-share picker gets one wait of 60 s for all its steps (each later step
still gets at least 10 s): the client prints what to pick before it may open,
and when nobody answers it closes the dialog and stops without asking again.
Drive mode on a desktop whose portal has no RemoteDesktop interface (Hyprland,
Sway) is refused before any dialog opens.
On Wayland, Freefall requests an embedded cursor only when the portal
reports support for it. Cancelling source selection ends the request.
The screen-share dialog is remembered (public #2608): Freefall asks the
portal to keep the choice until revoked (`persist_mode` 2, on SelectSources
for a screencast, on SelectDevices for screencast plus remote desktop) and
sends back the `restore_token` the last Start returned, so after you allow
it once (KDE: "allow without asking next time") the next run starts without
the dialog. Tokens are kept in `~/.freefall/portal-restore/` (folder 0700,
files 0600), one per session kind and source: full screen has its own, and
a Private-mode window has one per `--private` name (the file is named by
the SHA-256 of the whole name), so a window picked for one app is never
restored for full screen or another app. `--private pid:N` is never
remembered: a later process with that number is another app. When a
remembered window is restored, the run prints one line naming the app and
the token file to delete to pick another window. A token is used once and
replaced by the new one. If the portal refuses a saved token, it is deleted
and the dialog shows again; a cancelled dialog is not asked again in that
run. To forget every choice, delete that folder (or revoke it in the
desktop's settings).
After the Wayland portal opens the stream, Freefall waits up to 5 seconds
for the first usable PipeWire frame. If the portal omits the stream size
or reports an empty size, Freefall uses the frame dimensions.
The capture links only to the portal's own stream: by its `pipewire-serial`
(ScreenCast v6), or, from an older portal, by the node id that session
returned, and only when the portal's PipeWire remote lists that node. If it
does not, capture is refused; it never falls back to another node, such as
a camera.
Frames come as 32-bit RGB in shared memory or, for compositors that share
only DMA-BUFs and require a modifier (niri), as linear DMA-BUFs, which the
CPU reads directly. Only when neither matches does the client offer the tiled
layouts the GPU can import, once, and read those frames back through EGL and
GLES (libEGL.so.1 and libGLESv2.so.2, loaded then and not before). If there is
still no format in common, PipeWire's error ("no more input formats") stops
capture at once instead of after the 5 seconds.

`--private NAME` matches /proc comm, the executable name, X11 WM_CLASS or the
AT-SPI application name; two running instances are refused (use `pid:N`).
With several monitors it starts on the one that shows most of the app's top
window (X11; the first one when the app has no window yet).
The client sends `platform: "linux"` in session.create (the core derives it
from the client name).

What has run where:

- macOS: every pure part (pixels and JPEG, window ownership, paint tracking,
  the AT-SPI walk over a scripted bus, key maps, XInput2 mapping, portal
  parsing, target resolution, the stop-monitor rule) is unit-tested;
  `make check-linux` type-checks and clippy-checks all Linux code except the
  `pipewire` module.
- Real Linux (Ubuntu 24.04, Xvfb, throwaway machine): `scripts/e2e.sh`
  passes: background mode, and drive with the results read from the app's own
  window (clicks, drags, emoji and non-Latin text, German and Russian
  layouts, Caps Lock, a stop in the middle of a line).
- Drive with a real model on this computer (Qwen3-VL-4B), Ubuntu 24.04 on
  ARM64 in a virtual machine: XFCE on X11, and GNOME 46 on Wayland (headless,
  one virtual monitor). Typing, clicking, opening apps, answering yes,
  no and not at all, and stop. A 4B model is too small to finish many tasks well.
- The AppImage on the XFCE machine above, with a scripted model: typing (also
  other alphabets), questions, stops, takeover, `--private`, `ask_early`, a
  client or brain killed in the middle of a task, and a recorded run played back.
- Not yet run: tiled DMA-BUF frames from a real compositor and GPU, drive on
  KDE, more than one monitor or fractional scaling with drive on Wayland, and
  hosted models with drive.
- Real Wayland, reported by the contributors of the first-frame fix (#967)
  on their branches: Hyprland 0.56.2 with PipeWire 1.6.8 (Arch/Omarchy),
  full-screen and window capture against a loopback stub; GNOME (Ubuntu), a
  full-screen dry run against the brain with the fake model. KDE and wlroots
  still need live runs.
- Wayland Private mode: requires the portal to report a window `source_type`
  (ScreenCast v3+); streams with a monitor or omitted `source_type` are refused.
  No frame of the picked window is sent until it is drawn: frames that are all
  black (a buffer the compositor has not drawn into yet) are dropped, and the
  session fails if none is drawn in 5 s. The portal still does not say which
  process owns the picked window, so the binding is the user's pick in the
  dialog.

To test frame delivery without a desktop, run
`python3 clients/linux/scripts/pipewire_e2e.py` on Linux. It builds the test
offline and connects the client to a moving GStreamer pattern on a private
PipeWire server. It checks that frames change, a paused stream resumes
with fresh pixels, a closed source or server leaves no stale frame, and a
stream without a common format asks once for tiled DMA-BUFs and then ends.
Set `FREEFALL_GPU_TEST=1` for the unit tests that read a buffer back through
EGL (Mesa's software renderer will do).
It skips the portal picker and never opens a camera or desktop stream.
It needs the PipeWire build dependencies, cached Cargo
dependencies, `pipewire`, `pw-link`, `pw-dump`, and PyGObject with GStreamer's
`videotestsrc` and `pipewiresink` (Ubuntu: `pipewire-bin`, `python3-gi`,
`gir1.2-gstreamer-1.0`, `gstreamer1.0-plugins-base`, `gstreamer1.0-pipewire`).

The AppImage script remaps build paths in the binary (`--remap-path-prefix`),
drops pip's `direct_url.json`, and fails if the home or repo path appears in
the client, the brain or its metadata.

Hosted services (public #1250): the brain the AppImage or the Windows client
starts by itself keeps the shell's keys but runs with `serve
--only-named-hosted`, so the decision model and speech-to-text use a hosted
model only when you named one (`decider` / `stt` in the config file,
`FREEFALL_DECIDER` / `FREEFALL_STT`, `--decider` / `--stt`). Both
clients print at the start of every run which hosted services the brain sends
the screen, text or audio to, from its `session.created`; a job an older brain
does not report is printed as "an unknown service". `Freefall.AppImage brain`
and `freefall-brain.cmd` run by hand do not add the flag.

On Linux, if `--brain URL` selects an endpoint other than the default
`ws://127.0.0.1:8765/v1/session`, the AppImage connects the client directly.
Start the brain at that endpoint separately. `Freefall.AppImage client` never
starts a brain; it waits up to about 10 s for one that is still loading. The
client says that brain is not verified, as for any brain this launch did not
start.

Consent before the first frame: a run without `--text` connects, prints
"connected, no screen sent" and exits. It sends no frame, and the client
builds no screen or input backend for it (on Wayland no screen-share dialog).
A real run with `--text` names those hosted services, and the brain itself
when `--brain` is on another machine, then waits for Enter before its first
frame (`--yes` accepts without asking; no terminal and no `--yes` sends no
frame). What is shared and how to stop is printed after the yes. The yes is
kept per recipient in `~/.freefall/client-consent.json`
(`%USERPROFILE%\.freefall` on Windows), and a run that names a service not
accepted yet asks again, as the Mac app's disclosure does. `--fake` runs send
the fixture frame and do not ask.

Owner proof: a launcher that starts the brain (AppRun, `freefall.cmd`, the
Windows client's own start) gives it a fresh 32-byte token in
`FREEFALL_OWNER_TOKEN`, and the client the same token with
`FREEFALL_OWNER_BRAIN` naming that brain's URL. The client proves the token
with HMAC-SHA256 over a fresh nonce in `session.create` and stops with "brain
not verified" before any frame unless the brain proves it back in
`session.created` (the Mac app's handshake, `core/src/owner.rs`). A brain the
launch did not start is used but named: "brain not verified: this launch did
not start the brain". The Windows client starts its brain on the next free
port when another program (not a Freefall brain) holds the asked one.
`FREEFALL_OWNER_BRAIN` names the brain the token is for, so a token in the
environment is never offered to a brain at another address. Until the proof
matches, the client acts on nothing the brain sends. A brain started with a
token serves only the Freefall that started it, so a second launch while it
runs (a second AppImage, Start menu entry or terminal run) is refused: the
client says another Freefall is running and to close it first, and exits 3.

Dependencies are pinned exactly in `Cargo.toml` and fixed with checksums in
`Cargo.lock`; build with `--locked`. Add one only pinned, with a reason.
Linux: `x11rb` 0.13.2, `zbus` 5.19.3 (pure Rust), `jpeg-encoder` 0.6.1 (pure
Rust, all OSes), `pipewire` 0.9.2 (optional, needs libpipewire-0.3 and clang).
