// SPDX-License-Identifier: GPL-3.0-only

#[allow(clippy::result_large_err)] // Tungstenite supplies the handshake error type.
mod always_on_integration;
#[allow(clippy::result_large_err)] // Tungstenite supplies the handshake error type.
mod application_integration;
mod billing_parity;
mod config_parity;
mod history_integration;
mod http_integration;
mod learning_integration;
mod observation_integration;
#[allow(clippy::result_large_err)] // Tungstenite supplies the handshake error type.
mod realtime_integration;
mod text_parity;
