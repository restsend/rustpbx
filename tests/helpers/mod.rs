// tests/helpers/mod.rs
// Shared helpers for integration and E2E tests.
//
// Each integration test target compiles as its own crate, so a helper used
// by *some* tests but not all shows up as `dead_code` for the tests that
// don't touch it. The helpers below form a shared utility API intentionally
// exposed for any test to pick from; we silence the lint crate-wide here
// instead of littering individual items with attributes.
#![allow(dead_code)]

#[ctor::ctor(unsafe)]
fn init_rustls_crypto_provider() {
    #[allow(deprecated)]
    rustls::crypto::ring::default_provider()
        .install_default()
        .expect("Failed to install rustls crypto provider for integration tests");
}

pub mod cluster_harness;
pub mod test_server;
pub mod ws_harness;
