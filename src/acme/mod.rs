//! ACME via instant-acme with HTTP-01 challenges (ADR-0015): the background issuance/renewal task
//! ([`AcmeTask`], run in production by [`AcmeService`]), on-disk certificate storage (ADR-0016)
//! and HTTP-01 issuance of one certificate per hostname ([`Issuer`]).
//!
//! instant-acme is built on aws-lc-rs, and its HTTP client uses the process default provider
//! (ADR-0074, `src/tls.rs`).

mod account;
mod atomic;
mod certs;
mod challenge;
mod details;
mod dns;
mod issue;
mod task;

#[allow(
    unused_imports,
    reason = "part of the ACME API for its future callers (doctor, web UI)"
)]
pub use account::{AccountError, AccountStore};
#[allow(
    unused_imports,
    reason = "part of the ACME API for its future callers (doctor, web UI)"
)]
pub use certs::{CertEntry, CertError, CertMap, LoadReport, Validity};
pub use challenge::ChallengeMap;
pub use details::CertDetails;
#[cfg(test)]
pub use details::{ChainLink, KeyType};
#[cfg(test)]
pub use dns::Resolve;
pub use dns::{DnsCheck, DnsMismatch, DnsVerdict, PublicAddresses};
#[allow(
    unused_imports,
    reason = "part of the ACME API for its future callers (doctor, web UI)"
)]
pub use issue::{IssueError, IssueFailure, Issuer};
pub use task::{AcmeCommand, AcmeEvent, AcmeService, Backoff, BackoffStore, Backoffs};
