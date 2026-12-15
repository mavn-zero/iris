mod app;
mod capture;
mod gl;

use std::{
    env, fs,
    os::unix::{
        fs::PermissionsExt,
        net::{UnixListener, UnixStream},
    },
    path::PathBuf,
    process::ExitCode,
    thread,
    time::Duration,
};

use calloop::{
    EventLoop, channel,
    timer::{TimeoutAction, Timer},
};
use calloop_wayland_source::WaylandSource;
use smithay_client_toolkit::{
    compositor::CompositorState,
    output::OutputState,
    registry::RegistryState,
    seat::SeatState,
    shell::{
        WaylandSurface,
        wlr_layer::{Anchor, KeyboardInteractivity, Layer, LayerShell},
    },
};
use wayland_client::{Connection, globals::registry_queue_init};
use wayland_protocols::wp::pointer_gestures::zv1::client::zwp_pointer_gestures_v1::ZwpPointerGesturesV1;

use crate::app::{Config, Iris};

const VERSION: &str = env!("CARGO_PKG_VERSION");

struct SocketGuard(PathBuf);
impl Drop for SocketGuard {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

fn socket_path() -> PathBuf {
    let dir = env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/tmp"));
    dir.join("iris.sock")
}

fn parse_f32_range(flag: &str, val: &str, lo: f32, hi: f32) -> Result<f32, String> {
    let n = val
        .parse::<f32>()
        .map_err(|_| format!("invalid value '{val}' for {flag}"))?;
    if !n.is_finite() || n < lo || n > hi {
        return Err(format!("{flag} must be between {lo} and {hi} (got {val})"));
    }
    Ok(n)
}

fn parse_args() -> Result<Option<Config>, String> {
    let mut cfg = Config::default();
    let mut args = env::args().skip(1);

    while let Some(arg) = args.next() {
        let (flag, inline) = match arg.split_once('=') {
            Some((k, v)) if k.starts_with("--") => (k, Some(v)),
            _ => (arg.as_str(), None),
        };

        match flag {
            "-z" | "--zoom" => {
                let v = match inline {
                    Some(v) => v.to_string(),
                    None => args
                        .next()
                        .ok_or_else(|| format!("missing value for {flag}"))?,
                };
                cfg.zoom = parse_f32_range(flag, &v, 1.2, 8.0)?;
            }
            "-r" | "--radius" => {
                let v = match inline {
                    Some(v) => v.to_string(),
                    None => args
                        .next()
                        .ok_or_else(|| format!("missing value for {flag}"))?,
                };
                cfg.radius = parse_f32_range(flag, &v, 80.0, 460.0)?;
            }
            "-p" | "--pick" => cfg.pick = true,
            "-c" | "--copy" => {
                cfg.pick = true;
                cfg.copy = true;
            }
            "--flat" => cfg.glass = false,
            "--no-dim" => cfg.dim = 0.0,
            "-V" | "--version" => {
                println!("iris {VERSION}");
                return Ok(None);
            }
            "-h" | "--help" => {
                println!(
                    "iris {VERSION} — circular GPU magnifier for Wayland\n\n\
                     USAGE:\n  iris [OPTIONS]\n\n\
                     OPTIONS:\n  \
                     -z, --zoom <1.2..8.0>    Initial zoom factor (default: 2.5)\n  \
                     -r, --radius <80..460>   Initial lens radius in px (default: 170)\n  \
                     -p, --pick               Color picker mode (prints #RRGGBB to stdout)\n  \
                     -c, --copy               Also copy the picked color with wl-copy (implies --pick)\n  \
                     --flat                   Disable glass bevel & liquid stretch\n  \
                     --no-dim                 Don't dim the background\n  \
                     -V, --version            Show version\n  \
                     -h, --help               Show this help\n\n\
                     CONTROLS:\n  \
                     Scroll / Pinch / +/-     Zoom\n  \
                     Shift + Scroll / Pinch   Resize lens\n  \
                     Ctrl + Move              Precision mode (zoom-scaled fine movement)
                     Left-click / C           Pick color (with --pick)\n  \
                     P / Middle-click         Pin lens (left-drag to move)\n  \
                     G                        Toggle glass bevel / flat mode\n  \
                     0                        Reset zoom & radius\n  \
                     Esc / Q / Right-click    Close"
                );
                return Ok(None);
            }
            other => return Err(format!("unknown option '{other}' (try --help)")),
        }
    }

    Ok(Some(cfg))
}

fn run() -> Result<ExitCode, String> {
    let Some(cfg) = parse_args()? else {
        return Ok(ExitCode::SUCCESS);
    };

    let sock = socket_path();
    if UnixStream::connect(&sock).is_ok() {
        return Ok(if cfg.pick {
            ExitCode::FAILURE
        } else {
            ExitCode::SUCCESS
        });
    }
    if sock.exists() {
        let _ = fs::remove_file(&sock);
    }

    let listener = UnixListener::bind(&sock).map_err(|e| format!("failed to bind socket: {e}"))?;
    let _ = fs::set_permissions(&sock, fs::Permissions::from_mode(0o600));
    let _sock_guard = SocketGuard(sock);

    let (tx, rx) = channel::channel::<()>();
    thread::spawn(move || {
        if listener.accept().is_ok() {
            let _ = tx.send(());
        }
    });

    let conn =
        Connection::connect_to_env().map_err(|e| format!("failed to connect to Wayland: {e}"))?;
    let (globals, event_queue) = registry_queue_init(&conn)
        .map_err(|e| format!("failed to initialize Wayland registry: {e}"))?;
    let qh = event_queue.handle();

    let compositor = CompositorState::bind(&globals, &qh)
        .map_err(|_| "wl_compositor unavailable".to_string())?;
    let layer_shell = LayerShell::bind(&globals, &qh)
        .map_err(|_| "zwlr_layer_shell_v1 unavailable".to_string())?;
    let pointer_gestures = globals
        .bind::<ZwpPointerGesturesV1, _, _>(&qh, 1..=3, ())
        .ok();

    let surface = compositor.create_surface(&qh);
    let layer = layer_shell.create_layer_surface(&qh, surface, Layer::Overlay, Some("iris"), None);
    layer.set_anchor(Anchor::TOP | Anchor::BOTTOM | Anchor::LEFT | Anchor::RIGHT);
    layer.set_exclusive_zone(-1);
    layer.set_keyboard_interactivity(KeyboardInteractivity::Exclusive);
    layer.commit();

    let mut iris = Iris::new(
        RegistryState::new(&globals),
        SeatState::new(&globals, &qh),
        OutputState::new(&globals, &qh),
        layer,
        qh,
        conn.backend().display_ptr() as *mut _,
        pointer_gestures,
        cfg,
    );

    let mut event_loop: EventLoop<Iris> =
        EventLoop::try_new().map_err(|e| format!("calloop init failed: {e}"))?;
    let handle = event_loop.handle();

    WaylandSource::new(conn, event_queue)
        .insert(handle.clone())
        .map_err(|e| format!("failed to insert WaylandSource: {e}"))?;

    handle
        .insert_source(rx, |_, _, iris| iris.begin_close())
        .map_err(|e| format!("failed to insert toggle channel: {e}"))?;

    handle
        .insert_source(
            Timer::from_duration(Duration::from_secs(2)),
            |_, _, iris: &mut Iris| {
                iris.timeout_waiting_for_cursor();
                TimeoutAction::Drop
            },
        )
        .map_err(|e| format!("failed to insert pointer timeout: {e}"))?;

    while !iris.exit {
        event_loop
            .dispatch(None, &mut iris)
            .map_err(|e| format!("event loop dispatch failed: {e}"))?;
    }

    let err = iris.error.take();
    let picked = iris.picked;
    drop(iris);

    if let Some(e) = err {
        return Err(e);
    }
    if cfg.pick && !picked {
        return Ok(ExitCode::FAILURE);
    }
    Ok(ExitCode::SUCCESS)
}

fn main() -> ExitCode {
    match run() {
        Ok(code) => code,
        Err(e) => {
            eprintln!("iris: {e}");
            ExitCode::FAILURE
        }
    }
}
