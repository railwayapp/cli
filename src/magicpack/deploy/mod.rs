//! Railpack-parity deploy profiles.
//!
//! One submodule per railpack provider computes a
//! [`DeployProfile`](crate::magicpack::DeployProfile) from detection-time
//! facts; [`versions`] holds the default-version table and version-request
//! normalization. They follow railpack's providers: when the pinned railpack
//! release changes, update [`versions`] to match it.

pub mod deno;
pub mod elixir;
pub mod go;
pub mod java;
pub mod node;
pub mod python;
pub mod railpack_json;
pub mod ruby;
pub mod rust_lang;
pub mod versions;
