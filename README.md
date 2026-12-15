<h1 align="center">iris</h1>

<p align="center">
  A circular, GPU-rendered freeze-frame magnifier and color picker for Wayland.
  <br>
  One binary. One job. Zero idle cost.
</p>

<p align="center">
  <a href="LICENSE"><img alt="License: MIT" src="https://img.shields.io/badge/license-MIT-blue?style=flat-square"></a>
  <img alt="Rust 1.85+" src="https://img.shields.io/badge/rust-1.85%2B-orange?style=flat-square">
  <img alt="Wayland" src="https://img.shields.io/badge/display-Wayland-007ec6?style=flat-square">
</p>

https://github.com/user-attachments/assets/98b5943c-b57e-4dd3-b80a-31dff489dfcd

`iris` grabs one frame of your screen and shows a smooth, glass-like lens that follows your cursor. Run it again to dismiss it. Add `--pick` and it becomes a color picker that prints `#RRGGBB` to stdout; add `--copy` and it also puts the color on your clipboard.

```sh
iris           # open the lens (run again to close it)
iris --copy    # pick a color and copy it to the clipboard
```

## Highlights

- **Zero idle cost.** Redraws only while something is animating; the process sleeps completely when the lens is still.
- **Crisp optics.** 5-tap Catmull-Rom bicubic filtering plus contrast-adaptive sharpening, a convex glass bevel with edge dispersion, and a velocity-reactive stretch. Flat mode is one key away.
- **Spring physics.** The lens spawns from the cursor and collapses back into it with a damped spring.
- **A picker that shows its aim.** A zoom-scaled reticle pinpoints the target pixel while the lens rim updates live with the color underneath (framed by a contrast-adaptive hairline), and holding `Ctrl` slows pointer motion proportionally to the zoom level. `--pick` prints `#RRGGBB` to stdout, and `--copy` also copies it with `wl-copy`.
- **Unix-friendly.** No config files, nothing written to disk, errors on stderr, meaningful exit codes, and a single-instance toggle over a Unix socket. The clipboard is only touched when you ask.

## Requirements

- A Wayland compositor with `zwlr_layer_shell_v1` and either `ext-image-copy-capture-v1` or `zwlr_screencopy_manager_v1`.
- EGL with OpenGL ES 3.0, plus `libwayland-client` and `libxkbcommon` (loaded at runtime).
- Optional: [`wl-clipboard`](https://github.com/bugaevc/wl-clipboard) for `--copy` (bundled in the Nix package), and `zwp_pointer_gestures_v1` for touchpad pinch.

| Compositor | Status |
| --- | --- |
| Hyprland | Tested |
| Sway, River, Niri, other wlroots-style compositors | Expected to work, untested. Reports welcome |
| GNOME (Mutter) | Not supported: no `wlr-layer-shell` |

## Installation

### Nix (flakes)

Run it without installing:

```sh
nix run github:mavn-zero/iris
```

Or add it to your system or Home Manager configuration:

```nix
# flake.nix
inputs.iris.url = "github:mavn-zero/iris";

# configuration.nix / home.nix
environment.systemPackages = [
  inputs.iris.packages.${pkgs.stdenv.hostPlatform.system}.default
];
```

### Cargo

Requires Rust 1.85 or newer.

```sh
git clone [https://github.com/mavn-zero/iris](https://github.com/mavn-zero/iris)
cd iris
cargo build --release
install -Dm755 target/release/iris ~/.local/bin/iris
```

## Compositor setup

### Hyprland

Layer surfaces get compositor animations by default, which fight iris's own open/close spring. Disable them for the `iris` namespace (syntax for Hyprland 0.57+), then bind your keys:

```ini
layerrule = no_anim on, match:namespace iris

bind = ALT, Z, exec, iris
bind = ALT SHIFT, Z, exec, iris --copy
```

Running `iris` while an instance is open closes it, so one keybind works as a toggle.

<details>
<summary><b>Sway / Niri (untested)</b></summary>

```sh
# Sway
bindsym $mod+z exec iris
bindsym $mod+Shift+z exec iris --copy
```

```kdl
// Niri
binds {
    Mod+Z { spawn "iris"; }
    Mod+Shift+Z { spawn "iris" "--copy"; }
}
```

</details>

## Usage

```
iris [OPTIONS]
```

| Option | Description |
| --- | --- |
| `-z, --zoom <1.2..8.0>` | Initial zoom factor (default `2.5`) |
| `-r, --radius <80..460>` | Initial lens radius in px (default `170`) |
| `-p, --pick` | Color picker mode: print `#RRGGBB` to stdout |
| `-c, --copy` | Also copy the picked color with `wl-copy` (implies `--pick`) |
| `--flat` | Start with flat optics (no glass bevel or velocity stretch) |
| `--no-dim` | Don't dim the area outside the lens |
| `-V, --version` | Print the version |
| `-h, --help` | Print help |

Both `--zoom 3` and `--zoom=3` work. Out-of-range values are rejected with an error rather than silently clamped.

### Controls

| Input | Action |
| --- | --- |
| Scroll / Pinch / `+` / `-` | Zoom (`1.2x` to `8.0x`) |
| `Shift` + Scroll / Pinch | Resize the lens (`80` to `460` px) |
| `Ctrl` + Move | Precision mode (zoom-scaled fine cursor movement) |
| `P` / Middle-click | Pin or unpin the lens (left-drag moves it while pinned) |
| `G` | Toggle glass bevel / flat optics |
| `0` | Reset zoom and radius |
| Left-click / `C` | Pick the color under the reticle (with `--pick` / `--copy`) |
| `Esc` / `Q` / Right-click | Close |

## Known limitations

- **Fractional scaling.** iris renders at an integer buffer scale, so on fractional outputs (for example 1.25x or 1.5x) the compositor downsamples the overlay and the lens looks slightly soft. Support via `wp_fractional_scale_v1` and `wp_viewporter` is planned.
- **Freeze-frame, not live.** The magnified image is a snapshot taken when iris opens, so video and animations stay frozen. This is deliberate: one capture means no continuous screencopy stream and no lens capturing itself.

<details>
<summary><b>Exit codes and scripting recipes</b></summary>

| Code | Meaning |
| --- | --- |
| `0` | Closed normally, or a color was picked with `--pick` / `--copy` |
| `1` | An error occurred, or `--pick` / `--copy` was cancelled |

A second `iris --pick` that only toggles an already-open instance also exits `1`, so it never looks like a successful pick.

```sh
# Use the color without touching the clipboard
if c=$(iris --pick); then
  notify-send "iris" "Picked $c"
fi

# Copy it and keep a history
c=$(iris --pick) && [ -n "$c" ] && { wl-copy "$c"; echo "$c" >> ~/.colors; }
```

If `wl-copy` can't be started, iris prints `iris: failed to run wl-copy: <reason>` to stderr. The pick itself still succeeds and the color is still printed to stdout.

</details>

<details>
<summary><b>How it works</b></summary>

1. **Single instance.** iris binds `$XDG_RUNTIME_DIR/iris.sock` (mode `0600`). A second invocation pokes the socket to close the running instance and exits.
2. **Overlay and capture.** It maps a fullscreen `wlr-layer-shell` overlay with exclusive keyboard focus, waits for the pointer, hides the cursor, and captures one frame (8-bit or 10-bit) into shared memory. The frame is uploaded as a GLES 3.0 texture, lives in memory only, and is discarded on exit.
3. **Render.** One fragment shader draws the dimmed backdrop, the bicubic and sharpened magnified image, the glass rim (or live color-reactive rim in pick mode), the drop shadow, and the pick reticle.
4. **On-demand frames.** `wl_surface.frame` callbacks are scheduled only while a spring or the lens velocity is still settling.

| Path | Responsibility |
| --- | --- |
| `src/main.rs` | CLI parsing, single-instance socket, event loop, exit codes |
| `src/app.rs` | Overlay state machine, input handling, springs, picking |
| `src/capture.rs` | `ext-image-copy-capture` / `wlr-screencopy` backends, pixel decoding |
| `src/gl.rs` | EGL context and GLES 3.0 renderer |
| `src/shaders/` | `quad.vert` and `lens.frag` |

</details>

<details>
<summary><b>Troubleshooting</b></summary>

- **`zwlr_layer_shell_v1 unavailable`**: your compositor doesn't implement `wlr-layer-shell` (GNOME doesn't). iris can't run there.
- **Exits with an error right after launch**: run it from a terminal and read stderr; errors are printed as `iris: <message>`. Common causes are a missing capture protocol or no usable EGL/GLES3 config.
- **The lens flickers or fades in oddly on Hyprland**: add the `layerrule` from [Compositor setup](#hyprland).
- **`--copy` prints the color but nothing is copied**: make sure `wl-copy` is installed and on the `PATH` of whatever launches iris; keybind daemons often have a minimal environment.
- **Pressing the pick bind just closes the lens**: any `iris` invocation while one is open acts as a toggle. Press it once more to start a picker.
- **Stale `iris.sock` after a crash**: iris detects a dead socket and replaces it, or you can delete `$XDG_RUNTIME_DIR/iris.sock`.

</details>

<details>
<summary><b>Development</b></summary>

```sh
nix develop        # optional: toolchain and libraries
cargo run -- --help
cargo test
cargo fmt --check
cargo clippy -- -D warnings
```

The unit tests cover pixel format decoding, which is where channel-order bugs tend to hide. If you test iris on another compositor, please open an issue with the result so the compatibility table can grow.

</details>

## License

[MIT](LICENSE)
