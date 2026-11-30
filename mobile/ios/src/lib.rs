//! iOS entry, native adapters and platform-generated ACL tests for chan-mobile.

#![cfg_attr(not(target_os = "ios"), allow(dead_code))]

#[cfg(target_os = "ios")]
pub mod ios;
#[cfg(target_os = "ios")]
mod mobile_auth_ios;
#[cfg(target_os = "ios")]
mod pat_store;
#[cfg(target_os = "ios")]
mod platform;
#[cfg(test)]
mod runtime_capability;
#[cfg(any(test, feature = "test-support"))]
pub mod test_support;
#[cfg(any(target_os = "ios", test))]
mod webview_proxy;

#[cfg(target_os = "ios")]
pub use ios::ios_entry;
