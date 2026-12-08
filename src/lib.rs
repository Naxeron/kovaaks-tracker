//! KovaaK's Scenario Tracker — native Rust library core, desktop UI, and CI dataset publisher.

pub mod constants;
pub mod http;
pub mod publisher;
pub mod rate_limit;

#[cfg(feature = "app")]
pub mod api;
#[cfg(feature = "app")]
pub mod config;
#[cfg(feature = "app")]
pub mod credentials;
#[cfg(feature = "app")]
pub mod db;
#[cfg(feature = "app")]
pub mod eval;
#[cfg(feature = "app")]
pub mod formula_expr;
#[cfg(feature = "app")]
pub mod logging;
#[cfg(feature = "app")]
pub mod paths;
#[cfg(feature = "app")]
pub mod potential;
#[cfg(feature = "app")]
pub mod scoring;
#[cfg(feature = "app")]
pub mod stats;
#[cfg(feature = "app")]
pub mod table;
#[cfg(feature = "app")]
pub mod twin;
#[cfg(feature = "app")]
pub mod ui;
#[cfg(feature = "app")]
pub mod worker;
