// SPDX-License-Identifier: GPL-3.0-only
pub mod application;
pub mod audio_profile;
pub mod billing;
pub mod catalog;
pub mod coach;
pub mod config;
pub mod context;
pub mod dictionary;
pub mod embedding;
pub mod guard;
pub mod history;
pub mod http;
pub mod learning;
pub mod learning_store;
pub mod migration;
pub mod observation;
pub mod persistence;
pub mod provider;
pub mod scenes;
pub mod semantic_memory;
pub mod smart_context;
pub mod sync;
pub mod text;
pub mod wave;
pub mod workflow;

pub const PRODUCT_VERSION: &str = env!("VOCAL_MORE_PRODUCT_VERSION");
