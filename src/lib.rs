//! Blocking YouTube and Bilibili upload workflows for Rust applications.
//! Disable default features in Cargo to use the library without CLI support.

#[cfg(feature = "cli")]
#[doc(hidden)]
pub mod auth;
pub mod bilibili;
#[cfg(feature = "cli")]
#[doc(hidden)]
pub mod cli;
#[cfg(feature = "cli")]
#[doc(hidden)]
pub mod queue;
#[cfg(feature = "cli")]
#[doc(hidden)]
pub mod runtime;
pub mod studio;
pub mod upload;
