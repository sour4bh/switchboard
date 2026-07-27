//! Managed credentials and multi-account pooling.
//!
//! Phase A/B forward whatever credential the client sent (`auth = "passthrough"`).
//! A route marked `auth = "managed"` instead uses an account switchboard owns:
//! the client's own credential is stripped and one from the pool is injected.
//! That is what lets one harness drive a subscription it wasn't logged into, and
//! what lets several subscriptions share the load.

pub mod oauth;
pub mod pool;
pub mod quota;
pub mod store;

pub use pool::{Account, AccountPool, Quota, Strategy, Window};
pub use store::{Credential, Origin, Provider, Secret};
