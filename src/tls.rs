//! The TLS crypto provider hoster uses everywhere (ADR-0037).

use rustls::crypto::CryptoProvider;

/// The *ring* crypto provider.
pub struct Ring;

impl Ring {
    /// The provider, for a configuration that names its own.
    #[expect(
        deprecated,
        reason = "rustls deprecates ring for its lack of post-quantum key exchange; replacing it \
                  needs a decision that supersedes ADR-0037"
    )]
    pub fn provider() -> CryptoProvider {
        rustls::crypto::ring::default_provider()
    }

    /// Makes ring the process default unless one is installed already (Pingora installs ring
    /// too). reqwest is built without a bundled provider, so this comes before its clients.
    pub fn install_default() {
        let _ = Self::provider().install_default();
    }
}
