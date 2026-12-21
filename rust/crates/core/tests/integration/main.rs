// SPDX-License-Identifier: GPL-3.0-only

#[cfg(unix)]
mod native;
#[allow(clippy::result_large_err)] // Tungstenite supplies the handshake error type.
mod session;
mod wave2_audio_gate;
