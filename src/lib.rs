//! NZM — Named Zellij Manager
//!
//! A Rust CLI that turns zellij into a control plane for multi-agent
//! software development. Provides session orchestration, a robot-first
//! JSON API, agent coordination, durable state, and a TUI dashboard.

pub mod agent;
pub mod api;
pub mod audit;
pub mod checkpoint;
pub mod config;
pub mod layout;
pub mod policy;
pub mod registry;
pub mod session;
pub mod tui;
pub mod zellij;
