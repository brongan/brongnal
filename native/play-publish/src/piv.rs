//! Signs with the upload key in YubiKey PIV slot 9c over shared PC/SC.

use const_oid::db::rfc5912::RSA_ENCRYPTION;
use const_oid::ObjectIdentifier;
use pcsc::Disposition;
use pkcs1::der::Decode;
use sha2::{Digest, Sha256};
use tracing::{debug, info, warn};
use x509_cert::spki::SubjectPublicKeyInfoOwned;
use x509_cert::Certificate;
use yubikey::piv::{AlgorithmId, ManagementAlgorithmId, SlotId};
use yubikey::reader::Context;
use yubikey::YubiKey;

const SLOT: SlotId = SlotId::Signature;
const RSA_2048_BYTES: usize = 256;

/// DER prefix for RFC 8017 Appendix A.2.4 SHA-256 `DigestInfo` (with NULL
/// algorithm parameters) followed by a 32-byte digest.
const SHA256_DIGEST_INFO_PREFIX: [u8; 19] = [
    0x30, 0x31, 0x30, 0x0d, 0x06, 0x09, 0x60, 0x86, 0x48, 0x01, 0x65, 0x03, 0x04, 0x02, 0x01, 0x05,
    0x00, 0x04, 0x20,
];

#[derive(Debug, thiserror::Error)]
pub enum SignError {
    #[error("the upload certificate uses {0}, expected rsaEncryption")]
    NotRsaAlgorithm(ObjectIdentifier),
    #[error("the upload certificate's RSA key is malformed: {0}")]
    MalformedKey(#[source] pkcs1::der::Error),
    #[error("the upload certificate key is {bits} bits; PIV slot 9c requires RSA-2048")]
    UnsupportedKeySize { bits: usize },
    #[error("could not open PC/SC context: {0}")]
    Context(#[source] yubikey::Error),
    #[error("could not list PC/SC readers: {0}")]
    ListReaders(#[source] yubikey::Error),
    #[error("a YubiKey reader is in exclusive use by another process: {0}")]
    Busy(#[source] yubikey::Error),
    #[error("could not read PIV slot 9c metadata from YubiKey {serial}: {source}")]
    Metadata {
        serial: u32,
        #[source]
        source: yubikey::Error,
    },
    #[error("no connected YubiKey has the upload key in PIV slot 9c")]
    MissingKey,
    #[error("YubiKey {serial} refused to sign with PIV slot 9c (touch timed out or PIN required)")]
    NotAuthorized { serial: u32 },
    #[error("could not sign with YubiKey {serial} PIV slot 9c: {source}")]
    Sign {
        serial: u32,
        #[source]
        source: yubikey::Error,
    },
    #[error("YubiKey returned a {actual}-byte signature instead of {expected} bytes")]
    SignatureLength { expected: usize, actual: usize },
}

#[derive(Debug, PartialEq, Eq)]
struct Rsa2048Key {
    modulus: Vec<u8>,
    exponent: Vec<u8>,
}

trait PivCard: Sized {
    fn serial(&self) -> u32;
    fn slot_public_key(
        &mut self,
        slot: SlotId,
    ) -> yubikey::Result<Option<SubjectPublicKeyInfoOwned>>;
    fn sign_rsa2048(
        &mut self,
        slot: SlotId,
        padded: &[u8; RSA_2048_BYTES],
    ) -> yubikey::Result<Vec<u8>>;
    fn disconnect(self, disposition: Disposition) -> Result<(), (Self, yubikey::Error)>;
}

impl PivCard for YubiKey {
    fn serial(&self) -> u32 {
        self.serial().into()
    }

    fn slot_public_key(
        &mut self,
        slot: SlotId,
    ) -> yubikey::Result<Option<SubjectPublicKeyInfoOwned>> {
        match yubikey::piv::metadata(self, slot) {
            Ok(meta)
                if meta.algorithm == ManagementAlgorithmId::Asymmetric(AlgorithmId::Rsa2048) =>
            {
                Ok(meta.public)
            }
            // Empty slots return status 6A80/6A88, which `yubikey` maps to `GenericError`.
            Ok(_) | Err(yubikey::Error::GenericError) => Ok(None),
            // Firmware older than 5.3 lacks GET METADATA; fall back to the slot certificate.
            Err(yubikey::Error::NotSupported) => match yubikey::Certificate::read(self, slot) {
                Ok(cert) => Ok(Some(cert.cert.tbs_certificate.subject_public_key_info)),
                Err(yubikey::Error::InvalidObject) => Ok(None),
                Err(err) => Err(err),
            },
            Err(err) => Err(err),
        }
    }

    fn sign_rsa2048(
        &mut self,
        slot: SlotId,
        padded: &[u8; RSA_2048_BYTES],
    ) -> yubikey::Result<Vec<u8>> {
        Ok(yubikey::piv::sign_data(self, padded, AlgorithmId::Rsa2048, slot)?.to_vec())
    }

    fn disconnect(self, disposition: Disposition) -> Result<(), (Self, yubikey::Error)> {
        YubiKey::disconnect(self, disposition)
    }
}

/// Disconnects an open card with `Disposition::LeaveCard` on every exit path so
/// `pcsc::Card::drop` never issues `Disposition::ResetCard` and clears another
/// shared client's on-chip PIN cache.
struct LeaveCardGuard<C: PivCard>(Option<C>);

impl<C: PivCard> LeaveCardGuard<C> {
    fn new(card: C) -> Self {
        Self(Some(card))
    }

    fn card_mut(&mut self) -> &mut C {
        // `self.0` is initialized to `Some` in `new` and only taken in `Drop`.
        self.0.as_mut().expect("card still held before drop")
    }
}

impl<C: PivCard> Drop for LeaveCardGuard<C> {
    fn drop(&mut self) {
        if let Some(card) = self.0.take() {
            if let Err((card, err)) = card.disconnect(Disposition::LeaveCard) {
                warn!("could not disconnect YubiKey with LeaveCard: {err}");
                // Dropping `card` here would run `pcsc::Card::drop`, which
                // disconnects with `Disposition::ResetCard`.
                std::mem::forget(card);
            }
        }
    }
}

/// Returns a SHA256withRSA PKCS#1 v1.5 signature for `data`, made by the key
/// in `certificate` via PIV slot 9c over shared PC/SC.
pub fn sign(certificate: &Certificate, data: &[u8]) -> Result<Vec<u8>, SignError> {
    let expected = rsa_2048_key(&certificate.tbs_certificate.subject_public_key_info)?;
    let mut context = Context::open().map_err(SignError::Context)?;
    let readers = context.iter().map_err(SignError::ListReaders)?;
    sign_with_readers(
        &expected,
        data,
        readers.map(|reader| (reader.name().into_owned(), move || reader.open())),
    )
}

fn sign_with_readers<C, F, I>(
    expected: &Rsa2048Key,
    data: &[u8],
    readers: I,
) -> Result<Vec<u8>, SignError>
where
    C: PivCard,
    F: FnOnce() -> yubikey::Result<C>,
    I: IntoIterator<Item = (String, F)>,
{
    let mut sharing_violation = None;
    for (name, open) in readers {
        let card = match open() {
            Ok(card) => card,
            Err(
                err @ yubikey::Error::PcscError {
                    inner: Some(pcsc::Error::SharingViolation),
                },
            ) => {
                debug!("PC/SC reader {name} is busy: {err}");
                if sharing_violation.is_none() {
                    sharing_violation = Some(err);
                }
                continue;
            }
            Err(err) => {
                debug!("skipping PC/SC reader {name}: {err}");
                continue;
            }
        };

        let mut guard = LeaveCardGuard::new(card);
        let serial = guard.card_mut().serial();
        let spki = guard
            .card_mut()
            .slot_public_key(SLOT)
            .map_err(|source| SignError::Metadata { serial, source })?;
        let matches = spki
            .as_ref()
            .and_then(|spki| rsa_2048_key(spki).ok())
            .as_ref()
            == Some(expected);
        if !matches {
            debug!("YubiKey {serial} PIV slot 9c does not match upload certificate");
            continue;
        }

        let padded = emsa_pkcs1_v15_sha256(data);
        info!("touch YubiKey {serial} to sign with PIV slot 9c");
        let signature =
            guard
                .card_mut()
                .sign_rsa2048(SLOT, &padded)
                .map_err(|source| match source {
                    yubikey::Error::AuthenticationError => SignError::NotAuthorized { serial },
                    source => SignError::Sign { serial, source },
                })?;
        if signature.len() != RSA_2048_BYTES {
            return Err(SignError::SignatureLength {
                expected: RSA_2048_BYTES,
                actual: signature.len(),
            });
        }
        return Ok(signature);
    }

    if let Some(err) = sharing_violation {
        return Err(SignError::Busy(err));
    }
    Err(SignError::MissingKey)
}

fn rsa_2048_key(spki: &SubjectPublicKeyInfoOwned) -> Result<Rsa2048Key, SignError> {
    if spki.algorithm.oid != RSA_ENCRYPTION {
        return Err(SignError::NotRsaAlgorithm(spki.algorithm.oid));
    }
    let key = pkcs1::RsaPublicKey::from_der(spki.subject_public_key.raw_bytes())
        .map_err(SignError::MalformedKey)?;
    let modulus = key.modulus.as_bytes();
    if modulus.len() != RSA_2048_BYTES {
        let bits = modulus.len() * 8 - modulus.first().map_or(0, |b| b.leading_zeros() as usize);
        return Err(SignError::UnsupportedKeySize { bits });
    }
    Ok(Rsa2048Key {
        modulus: modulus.to_vec(),
        exponent: key.public_exponent.as_bytes().to_vec(),
    })
}

/// Encodes `data` as a 256-byte EMSA-PKCS1-v1_5 SHA-256 block (RFC 8017 §9.2).
fn emsa_pkcs1_v15_sha256(data: &[u8]) -> [u8; RSA_2048_BYTES] {
    let digest = Sha256::digest(data);
    let mut block = [0xff; RSA_2048_BYTES];
    let suffix_len = SHA256_DIGEST_INFO_PREFIX.len() + digest.len();
    let sep = RSA_2048_BYTES - suffix_len - 1;
    block[0] = 0x00;
    block[1] = 0x01;
    block[sep] = 0x00;
    block[sep + 1..sep + 1 + SHA256_DIGEST_INFO_PREFIX.len()]
        .copy_from_slice(&SHA256_DIGEST_INFO_PREFIX);
    block[sep + 1 + SHA256_DIGEST_INFO_PREFIX.len()..].copy_from_slice(&digest);
    block
}

#[cfg(test)]
#[path = "piv_tests.rs"]
mod tests;
