//! Windows executable icon.
//!
//! A CLI binary does not need this, but a user who downloads `hauler.exe`,
//! double-clicks it, or pins it to the taskbar does see the icon — and without
//! this file it is the generic Rust placeholder. The `cfg` is evaluated for the
//! *host*, so only a native Windows build embeds anything; the macOS, Linux and
//! musl jobs skip it entirely (the build-dependency is target-gated too).

fn main() {
    #[cfg(windows)]
    embed_resource::compile("assets/hauler.rc", embed_resource::NONE);
}
