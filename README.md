# anchor-pipewire

Minimal, zero-bindgen Rust crate that dynamically loads `libpipewire-0.3.so.0` at runtime (`dlopen`) for:

- **`PipeWireVideoStream`**: Connect to an XDG ScreenCast PipeWire remote fd + node ID and receive raw `BGRx`/`BGRA`/`RGBx`/`RGBA` frames.
- **`PipeWireCameraSink`**: Register an unprivileged `Video/Source` virtual camera node (`anchor_camera`) and push planar `I420` frames without `v4l2loopback` or root.
- **`is_available()`**: Probe whether `libpipewire-0.3.so.0` is present on the host without failing at startup.

No `libpipewire-0.3-dev`, `libclang`, or `bindgen` build-time dependencies are required.
