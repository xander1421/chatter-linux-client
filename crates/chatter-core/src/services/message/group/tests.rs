use super::*;

include!("tests/distribution.rs");
include!("tests/recovery.rs");
include!("tests/delivery.rs");
include!("tests/membership.rs");

// The fixtures this trace drives (loopback Shield routes, fixture storage
// roots, fixture uploads) exist only with onion + dev-trust-root.
#[cfg(all(feature = "onion", feature = "dev-trust-root"))]
#[path = "tests/privacy_trace.rs"]
mod privacy_trace;
