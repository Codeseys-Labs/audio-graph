# Sentry Rust SDK 0.48.4

AudioGraph uses Sentry's async reqwest transport for desktop crash reports.
The only change to the published build inputs is the removal of `"blocking"`
from `[dependencies.reqwest].features` in the normalized `Cargo.toml`.
The sender uses `reqwest::Client` on Sentry's Tokio worker. Keeping the sender
also preserves its rate-limit handling, queue, flush, Rustls certificate
verification and reqwest proxy selection. [Upstream sender](https://github.com/getsentry/sentry-rust/blob/0.48.4/sentry/src/transports/reqwest.rs)

The [0.48.5 manifest](https://github.com/getsentry/sentry-rust/blob/0.48.5/sentry/Cargo.toml)
and [0.49.6 manifest](https://github.com/getsentry/sentry-rust/blob/0.49.6/sentry/Cargo.toml)
also enable `reqwest/blocking` (checked 2026-12-07). The SDK offers curl and
ureq transports. Switching to either would change the HTTP client. In
particular, ureq's default Rustls configuration uses WebPKI roots, and the
SDK sets its proxy from the DSN scheme and Sentry's proxy options. The current
reqwest client uses the platform verifier and can use system proxy discovery.
[Sentry's ureq transport](https://github.com/getsentry/sentry-rust/blob/0.48.4/sentry/src/transports/ureq.rs)

## Verify the copy

The SHA-256 of the [published crate](https://static.crates.io/crates/sentry/sentry-0.48.4.crate)
is `82719d9cd9d2686541dc49875f7944ab71348edfcc6a5686414b22ea0b6d9b29`.
Compare `src/`, `build.rs`, `README.md`, and `LICENSE` byte for byte against
the archive, then diff `Cargo.toml` for the single feature removal. The MIT
license is included. Upstream examples, tests, and release metadata are
omitted. The other Sentry crates still resolve from the registry.

## Return to the published crate

When a published SDK's reqwest transport drops the blocking feature, remove
this directory and the Sentry patch and pin in the desktop manifest. Remove
its entry in `scripts/audit-vendored-lock.py`, regenerate the lockfile and
repeat the [desktop transport checks](../../../docs/ops/sentry-observability.md#check-the-desktop-transport).
