//! The TLS crypto provider hoster uses everywhere: aws-lc-rs, which prefers the post-quantum
//! hybrid key exchange X25519MLKEM768 and falls back to classical groups (ADR-0074).
//!
//! Pingora installs ring as the process default when it finds none, and ring has no post-quantum
//! key exchange. So [`Provider::install_default`] runs first in `main`, and again wherever a
//! Pingora server or a client that uses the default is built, for the tests that start there.

use rustls::crypto::{CryptoProvider, aws_lc_rs};

/// The aws-lc-rs crypto provider.
pub struct Provider;

impl Provider {
    /// The provider, for a configuration that names its own.
    pub fn get() -> CryptoProvider {
        aws_lc_rs::default_provider()
    }

    /// Makes aws-lc-rs the process default, unless one is installed already.
    pub fn install_default() {
        let _ = Self::get().install_default();
    }
}
