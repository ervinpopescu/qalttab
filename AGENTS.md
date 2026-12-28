# qalttab

## Commands

```bash
cargo build --release                     # build
cargo run --release                       # run (requires a running Qtile-Wayland session)
cargo test                                # unit and integration tests
cargo clippy --all-targets -- -D warnings # lint
cargo fmt --check                         # format check
```

## Architecture

qalttab is a Qtile alt-tab switcher overlay running on Wayland. It renders a centered `zwlr_layer_shell_v1` Overlay surface using double-buffered `wl_shm` software rendering (`tiny-skia`, `resvg`, `ttf-parser`) and a single-threaded `poll()` event loop.

**Data flow:**

1. **`ipc.rs`** - Non-blocking Unix socket server at `$XDG_CACHE_HOME/qtile/qalttab.$WAYLAND_DISPLAY`. Streams arbitrarily large JSON payloads (up to 16 MiB) from Qtile hooks in strict acceptance order (`seq`) with `message_type` (`cycle_windows` or `client_focus`), `focus_index`, and typed `WindowEntry` records (`id`, `name`, `class`, `group_name`, `group_label`).

2. **`qaltd.rs`** - Spawns `libinput debug-events --show-keycodes` with non-blocking stdout and Linux `PR_SET_PDEATHSIG` cleanup, and parses Alt key press/release events.

3. **`state.rs`** - Pure switcher state machine (`SwitcherState`). Tracks selection by stable window ID (`selected_wid`) so closing windows while the list is open keeps selection anchored on the right surviving window, prevents out-of-order key press clobbering, handles fast Alt+Tab taps, and computes O(1) visible slices for large window lists.

4. **`icons.rs` & `render.rs`** - Targeted `apps/` + `pixmaps/` icon lookup with hit/miss raster cache (`resvg` for SVG, `png` for PNG) and cached glyph rendering (`ttf-parser` + `tiny-skia`). Only lays out and draws the visible slice of cards, clamped to the active Wayland output bounds.

5. **`wayland.rs` & `ui.rs`** - `WaylandOverlay` manages the `zwlr_layer_shell_v1` Overlay surface (with exclusive keyboard interactivity while open), `wl_shm` buffers (released when hidden), `wl_output` bounds, `wl_pointer` hover/click/middle-click events, and `wl_keyboard` Tab/Shift+Tab cycling and Escape cancel. `ui.rs` drives the `poll()` loop with clean `SIGTERM`/`SIGINT` shutdown and dispatches Qtile focus/kill/hook commands to a single background worker thread via `qtile-cmd-client`.

6. **`config.rs`** - YAML config loaded via `confy` from the default config dir (`qalttab/config.yml`). Covers fonts, colors, icon themes, sizes, visible UI items (`icon`, `name`, `group_name`, `group_label`), and layout orientation.

**Qtile side:** Requires an `alttab_hooks` module in the Qtile config that sends IPC messages to the socket and handles the `alt_release` user hook. See the README link for the reference implementation.

**Single-instance guard:** `run_ui()` acquires an exclusive non-blocking `flock` on `<socket_path>.lock`.
