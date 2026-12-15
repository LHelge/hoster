//! What a certificate says about itself, for the certificates page's details: [`CertDetails`],
//! read from the parsed chain once when the certificate is loaded or installed.

use std::fmt;
use std::time::SystemTime;

use sha2::{Digest, Sha256};
use x509_parser::asn1_rs::Oid;
use x509_parser::certificate::X509Certificate;
use x509_parser::extensions::GeneralName;
use x509_parser::objects::{oid_registry, oid2sn};
use x509_parser::public_key::PublicKey;
use x509_parser::x509::{SubjectPublicKeyInfo, X509Name};

use super::certs::Validity;

/// A public key's algorithm and size (`ECDSA P-384`, `RSA 2048`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KeyType {
    EcdsaP256,
    EcdsaP384,
    Rsa(usize),
    /// Anything else, by its algorithm's name or object identifier.
    Other(String),
}

impl KeyType {
    const P256: &str = "1.2.840.10045.3.1.7";
    const P384: &str = "1.3.132.0.34";
}

impl From<&SubjectPublicKeyInfo<'_>> for KeyType {
    fn from(spki: &SubjectPublicKeyInfo<'_>) -> Self {
        let algorithm = &spki.algorithm;
        match spki.parsed() {
            Ok(PublicKey::RSA(rsa)) => KeyType::Rsa(rsa.key_size()),
            Ok(PublicKey::EC(_)) => {
                let curve = algorithm
                    .parameters
                    .as_ref()
                    .and_then(|parameters| parameters.as_oid().ok())
                    .map(|oid| oid.to_id_string());
                match curve.as_deref() {
                    Some(Self::P256) => KeyType::EcdsaP256,
                    Some(Self::P384) => KeyType::EcdsaP384,
                    Some(other) => KeyType::Other(format!("EC {other}")),
                    None => KeyType::Other("EC".to_owned()),
                }
            }
            _ => KeyType::Other(Algorithm(&algorithm.algorithm).to_string()),
        }
    }
}

impl fmt::Display for KeyType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            KeyType::EcdsaP256 => f.write_str("ECDSA P-256"),
            KeyType::EcdsaP384 => f.write_str("ECDSA P-384"),
            KeyType::Rsa(bits) => write!(f, "RSA {bits}"),
            KeyType::Other(name) => f.write_str(name),
        }
    }
}

/// An algorithm as its short name (`ecdsa-with-SHA384`), or its object identifier.
struct Algorithm<'a>(&'a Oid<'a>);

impl fmt::Display for Algorithm<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match oid2sn(self.0, oid_registry()) {
            Ok(name) => f.write_str(name),
            Err(_) => f.write_str(&self.0.to_id_string()),
        }
    }
}

/// One certificate of the chain, as served.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChainLink {
    /// The subject's common name, or its whole distinguished name without one.
    pub subject: String,
    /// The issuer, named the same way.
    pub issuer: String,
    pub key: KeyType,
    pub not_after: SystemTime,
}

impl ChainLink {
    fn name(name: &X509Name<'_>) -> String {
        name.iter_common_name()
            .find_map(|attr| attr.as_str().ok())
            .map_or_else(|| name.to_string(), str::to_owned)
    }

    /// The date its validity ends (`2027-03-12`).
    pub fn until(&self) -> String {
        let at = humantime::format_rfc3339_seconds(self.not_after).to_string();
        at.get(..10).unwrap_or(&at).to_owned()
    }
}

impl From<&X509Certificate<'_>> for ChainLink {
    fn from(cert: &X509Certificate<'_>) -> Self {
        Self {
            subject: Self::name(cert.subject()),
            issuer: Self::name(cert.issuer()),
            key: KeyType::from(cert.public_key()),
            not_after: Validity::from(cert).not_after,
        }
    }
}

/// The details of a host's certificate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CertDetails {
    /// The DNS subject alternative names.
    pub names: Vec<String>,
    pub key: KeyType,
    /// The algorithm the CA signed the leaf with (`ecdsa-with-SHA384`).
    pub signature: String,
    /// The serial number in colon-separated hex.
    pub serial: String,
    /// The SHA-256 fingerprint of the leaf, in colon-separated hex.
    pub sha256: String,
    /// The CA certificates served after the leaf, in order.
    pub chain: Vec<ChainLink>,
}

impl CertDetails {
    /// The details of `leaf`, whose DER encoding is `der`, served with `chain`.
    pub(super) fn new<'a, 'b: 'a>(
        leaf: &X509Certificate<'_>,
        der: &[u8],
        chain: impl IntoIterator<Item = &'a X509Certificate<'b>>,
    ) -> Self {
        let names = match leaf.subject_alternative_name() {
            Ok(Some(san)) => san
                .value
                .general_names
                .iter()
                .filter_map(|name| match name {
                    GeneralName::DNSName(dns) => Some((*dns).to_owned()),
                    _ => None,
                })
                .collect(),
            _ => Vec::new(),
        };
        let sha256 = Sha256::digest(der)
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<Vec<_>>()
            .join(":");
        Self {
            names,
            key: KeyType::from(leaf.public_key()),
            signature: Algorithm(&leaf.signature_algorithm.algorithm).to_string(),
            serial: leaf.raw_serial_as_string(),
            sha256,
            chain: chain.into_iter().map(ChainLink::from).collect(),
        }
    }
}
