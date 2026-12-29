# qalttab

## Commands

```bash
cargo build --release                     # build
cargo run --release                       # run (Linux Wayland or macOS)
cargo test                                # unit and integration tests
cargo clippy --all-targets -- -D warnings # lint
cargo fmt --check                         # format check
```

## Architecture

qalttab is a Qtile alt-tab switcher overlay supporting Linux Wayland (`zwlr_layer_shell_v1` + `wl_shm`) and native macOS (`NSPanel` + CoreGraphics `CGImage`), backed by a shared pure-Rust `tiny-skia` software renderer (`resvg`, `ttf-parser`). It supports both legacy Python Qtile (`alttab_hooks` + `qtile-cmd-client`) on Linux and pure-Rust `qtile-rs` (JSON IPC + `subscribe` NDJSON event stream) on Linux and macOS.

**Data flow:**

1. **`ipc.rs`** - Non-blocking Unix socket server at `$XDG_CACHE_HOME/qtile/qalttab.<display>`. It uses `$WAYLAND_DISPLAY` when set, with `wayland-0` and `macos` as the Linux and macOS defaults. It accepts JSON payloads up to 16 MiB and sorts ready messages by connection sequence number. It handles `alttab_hooks` payloads (`cycle_windows`, `client_focus`) and `qtile-rs` triggers (`cycle_next`, `cycle_prev`, `commit`, `cancel`).

2. **`qtile_rs.rs`** - Direct JSON IPC client (`[selectors, name, args, kwargs, lifted]` with half-close write and `[status, result]` EOF response; no `marshal`, `eval`, or `fire_user_hook`), `subscribe` NDJSON event stream (`client_managed`, `client_focus`, `client_killed`, `layout_change`) with automatic reconnect and snapshot re-sync, and pure `MruTracker`.

3. **`qaltd.rs` (Linux) & `macos.rs` (macOS)** - Modifier release monitors: `libinput debug-events --show-keycodes` with Linux `PR_SET_PDEATHSIG` cleanup on Linux, and listen-only `CGEventTap` for Option/Command release on macOS (degrading softly without panicking or busy-spinning if Accessibility permission is not granted).

4. **`state.rs`** - Pure switcher state machine (`SwitcherState`). Tracks selection by stable window ID (`selected_wid`) so closing windows while the list is open keeps selection anchored on the right surviving window, prevents out-of-order key press clobbering, handles fast Alt/Option+Tab taps, supports direction-based cycling without `alttab_hooks`, and computes O(1) visible slices for large window lists.

5. **`icons.rs` & `render.rs`** - Targeted freedesktop `apps/` + `pixmaps/` lookup on Linux and `.app` / `.icns` / `NSWorkspace` lookup on macOS, with hit/miss raster cache (`resvg`, `png`, `.icns`) and cached glyph rendering (`ttf-parser` + `tiny-skia`) with platform system font fallback. Only lays out and draws the visible slice of cards, clamped to active display bounds.

6. **`wayland.rs` (Linux), `macos.rs` (macOS), & `ui.rs`** - `WaylandOverlay` manages the Linux `zwlr_layer_shell_v1` Overlay surface (with exclusive keyboard interactivity while open), `wl_shm` buffers (released when hidden), `wl_output` bounds, `wl_pointer` hover/click/middle-click events, and `wl_keyboard` Tab/Shift+Tab cycling, Alt release, and Escape cancel; `MacosOverlay` manages a borderless, floating, non-activating centered `NSPanel` and `CGImage` buffer (released on hide). `ui.rs` drives the event loop with clean `SIGTERM`/`SIGINT` shutdown, wires the `WmBackend` trait (`PythonQtileBackend` and `QtileRsBackend`), and handles CLI trigger subcommands (`qalttab cycle`, `cycle-prev`, `commit`, `cancel`).

7. **`config.rs`** - YAML config loaded via `confy` from the default config dir (`qalttab/config.yml`). Covers fonts, colors, icon themes, sizes, visible UI items (`icon`, `name`, `group_name`, `group_label`), and layout orientation.

**Single-instance guard:** `run_ui_with_args()` acquires an exclusive non-blocking `flock` on `<socket_path>.lock`.
