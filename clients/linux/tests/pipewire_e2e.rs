//! Real PipeWire, no desktop. The companion script creates a private server.
#![cfg(all(target_os = "linux", feature = "pipewire"))]

use std::cell::RefCell;
use std::collections::HashMap;
use std::os::fd::OwnedFd;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use freefall_linux::{gpu::Gpu, pixels, portal::Stream, portal_dbus::FrameSource, pw::PipeWireFrames};
use pipewire as pw;

#[test]
#[ignore = "requires the private server in clients/linux/scripts/pipewire_e2e.py"]
fn private_video_stream() {
    let runtime = std::env::var_os("PIPEWIRE_RUNTIME_DIR").unwrap();
    let node = std::env::var("FREEFALL_TEST_NODE").unwrap().parse().unwrap();
    let socket = UnixStream::connect(Path::new(&runtime).join("freefall-test")).unwrap();
    let stream = Stream {
        node,
        ..Default::default()
    };
    let source = PipeWireFrames::start(OwnedFd::from(socket).into(), &stream, false).unwrap();
    let read = || {
        let f = source.wait_frame(Duration::from_secs(3)).unwrap();
        assert_eq!([f.width, f.height], [320, 240]);
        pixels::to_rgb(&f.data, f.width, f.height, f.stride, f.format).unwrap()
    };
    let first = read();
    assert!(first.iter().any(|&v| v != 0));
    let start = Instant::now();
    while read() == first {
        assert!(start.elapsed() < Duration::from_secs(2), "stale video frame");
        std::thread::sleep(Duration::from_millis(30));
    }

    // Pause and start the source (the format stays), then unlink and
    // relink the source. Both clear old pixels, and neither may turn into a
    // terminal stream error.
    let signal = |name| std::fs::write(Path::new(&runtime).join(name), []).unwrap();
    let wait_until_empty = || {
        let start = Instant::now();
        while source.wait_frame(Duration::ZERO).is_ok() {
            assert!(
                start.elapsed() < Duration::from_secs(3),
                "last frame remained available"
            );
            std::thread::sleep(Duration::from_millis(30));
        }
        assert!(source.wait_frame(Duration::from_millis(100)).is_err());
    };
    signal("hold-video");
    wait_until_empty();
    signal("start-video");
    assert!(read().iter().any(|&v| v != 0));
    signal("pause-video");
    wait_until_empty();
    signal("resume-video");
    assert!(read().iter().any(|&v| v != 0));

    // The harness stops either the video source alone or the entire server.
    signal("stop-video");
    wait_until_empty();
}

/// Refuses every capture stream the way WirePlumber does when a link finds no
/// common format: an error on the stream's node. Counts them in `refused`.
fn session_manager_without_a_format(refused: Arc<AtomicUsize>) {
    let mainloop = pw::main_loop::MainLoopRc::new(None).unwrap();
    let context = pw::context::ContextRc::new(&mainloop, None).unwrap();
    let core = context.connect_rc(None).unwrap();
    let registry = core.get_registry_rc().unwrap();
    let bind = registry.clone();
    let clients = RefCell::new(HashMap::new());
    let bound = RefCell::new(Vec::new());
    let _listener = registry
        .add_listener_local()
        .global(move |g| match g.type_ {
            pw::types::ObjectType::Client => {
                clients.borrow_mut().insert(g.id, g.to_owned());
            }
            pw::types::ObjectType::Node => {
                let prop = |key| g.props.and_then(|p| p.get(key));
                let owner = prop("client.id").and_then(|id| id.parse().ok());
                if prop("media.class") != Some("Stream/Input/Video") {
                    return;
                }
                let client: pw::client::Client = bind.bind(&clients.borrow()[&owner.unwrap()]).unwrap();
                client.error(g.id, -32, "no more input formats");
                bound.borrow_mut().push(client);
                refused.fetch_add(1, Ordering::SeqCst);
            }
            _ => {}
        })
        .register();
    mainloop.run();
}

/// The stream asks once more, for tiled DMA-BUFs, when a GPU can read them,
/// and then ends with the reason: it does not hang and does not ask forever.
#[test]
#[ignore = "requires the private server in clients/linux/scripts/pipewire_e2e.py"]
fn no_common_format() {
    pw::init();
    let refused = Arc::new(AtomicUsize::new(0));
    let count = refused.clone();
    std::thread::spawn(move || session_manager_without_a_format(count));
    let runtime = std::env::var_os("PIPEWIRE_RUNTIME_DIR").unwrap();
    let node = std::env::var("FREEFALL_TEST_NODE").unwrap().parse().unwrap();
    let socket = UnixStream::connect(Path::new(&runtime).join("freefall-test")).unwrap();
    let stream = Stream {
        node,
        ..Default::default()
    };
    let source = PipeWireFrames::start(OwnedFd::from(socket).into(), &stream, false).unwrap();
    let error = source.wait_frame(Duration::from_secs(5)).unwrap_err();
    assert!(error.contains("no more input formats"), "{error}");
    std::thread::sleep(Duration::from_millis(300));
    let asked = refused.load(Ordering::SeqCst);
    println!("the client asked {asked} time(s)");
    let gpu = Gpu::open().is_ok_and(|g| !g.modifiers(u32::from_le_bytes(*b"XR24")).is_empty());
    assert_eq!(asked, if gpu { 2 } else { 1 });
}
