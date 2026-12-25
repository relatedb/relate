//! ADR-0703's cargo-feature gate: a build without the `vortex-store` feature
//! refuses the opt-in loudly at the open, naming the feature, instead of
//! silently opening without the store.

#![cfg(not(feature = "vortex-store"))]

use relate::{Database, OpenOptions};

#[test]
fn the_typed_field_on_a_feature_less_build_fails_the_open() {
    let error = Database::open_with(
        ":memory:",
        OpenOptions {
            vortex_store: true,
            ..Default::default()
        },
    )
    .err()
    .expect("a feature-less build refuses the opt-in");
    let message = error.to_string();
    assert!(
        message.contains("not compiled into this build") && message.contains("vortex-store"),
        "the refusal names the missing feature: {message}"
    );
}
