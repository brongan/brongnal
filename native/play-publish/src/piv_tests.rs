use super::*;
use const_oid::db::rfc5912::{ID_EC_PUBLIC_KEY, SHA_256_WITH_RSA_ENCRYPTION};
use pkcs1::der::asn1::{BitString, UintRef};
use pkcs1::der::Encode;
use std::cell::RefCell;
use std::rc::Rc;
use std::str::FromStr;
use std::time::Duration;
use x509_cert::certificate::{TbsCertificate, Version};
use x509_cert::name::Name;
use x509_cert::serial_number::SerialNumber;
use x509_cert::spki::AlgorithmIdentifierOwned;
use x509_cert::time::Validity;

type FakeReader = (String, Box<dyn FnOnce() -> yubikey::Result<FakeCard>>);

#[derive(Debug, Default)]
struct CardLog {
    dispositions: Vec<Disposition>,
    dropped_without_disconnect: usize,
    signed_slot: Option<SlotId>,
    signed_input: Option<[u8; RSA_2048_BYTES]>,
}

struct FakeCard {
    serial: u32,
    slot_key: Option<yubikey::Result<Option<SubjectPublicKeyInfoOwned>>>,
    sign_result: Option<yubikey::Result<Vec<u8>>>,
    disconnect_error: Option<yubikey::Error>,
    disconnected: bool,
    log: Rc<RefCell<CardLog>>,
}

impl FakeCard {
    fn new(
        serial: u32,
        slot_key: yubikey::Result<Option<SubjectPublicKeyInfoOwned>>,
        sign_result: yubikey::Result<Vec<u8>>,
    ) -> (Self, Rc<RefCell<CardLog>>) {
        let log = Rc::new(RefCell::new(CardLog::default()));
        let card = Self {
            serial,
            slot_key: Some(slot_key),
            sign_result: Some(sign_result),
            disconnect_error: None,
            disconnected: false,
            log: Rc::clone(&log),
        };
        (card, log)
    }

    fn with_disconnect_error(mut self, err: yubikey::Error) -> Self {
        self.disconnect_error = Some(err);
        self
    }
}

impl PivCard for FakeCard {
    fn serial(&self) -> u32 {
        self.serial
    }

    fn slot_public_key(
        &mut self,
        slot: SlotId,
    ) -> yubikey::Result<Option<SubjectPublicKeyInfoOwned>> {
        assert_eq!(slot, SlotId::Signature);
        // Test fixture always populates `slot_key` for one inspection per card.
        self.slot_key.take().expect("slot_public_key called once")
    }

    fn sign_rsa2048(
        &mut self,
        slot: SlotId,
        padded: &[u8; RSA_2048_BYTES],
    ) -> yubikey::Result<Vec<u8>> {
        let mut log = self.log.borrow_mut();
        log.signed_slot = Some(slot);
        log.signed_input = Some(*padded);
        // Test fixture populates `sign_result` for one sign attempt per card.
        self.sign_result.take().expect("sign_rsa2048 called once")
    }

    fn disconnect(mut self, disposition: Disposition) -> Result<(), (Self, yubikey::Error)> {
        self.log.borrow_mut().dispositions.push(disposition);
        if let Some(err) = self.disconnect_error.take() {
            return Err((self, err));
        }
        self.disconnected = true;
        Ok(())
    }
}

impl Drop for FakeCard {
    fn drop(&mut self) {
        if !self.disconnected {
            self.log.borrow_mut().dropped_without_disconnect += 1;
        }
    }
}

fn rsa_spki(modulus: &[u8]) -> Result<SubjectPublicKeyInfoOwned, Box<dyn std::error::Error>> {
    let exponent = [0x01, 0x00, 0x01];
    let der = pkcs1::RsaPublicKey {
        modulus: UintRef::new(modulus)?,
        public_exponent: UintRef::new(&exponent)?,
    }
    .to_der()?;
    Ok(SubjectPublicKeyInfoOwned {
        algorithm: AlgorithmIdentifierOwned {
            oid: RSA_ENCRYPTION,
            parameters: Some(x509_cert::der::Any::null()),
        },
        subject_public_key: BitString::from_bytes(&der)?,
    })
}

fn certificate_with_spki(
    spki: SubjectPublicKeyInfoOwned,
) -> Result<Certificate, Box<dyn std::error::Error>> {
    let name = Name::from_str("CN=Upload Test")?;
    let sig_alg = AlgorithmIdentifierOwned {
        oid: SHA_256_WITH_RSA_ENCRYPTION,
        parameters: Some(x509_cert::der::Any::null()),
    };
    Ok(Certificate {
        tbs_certificate: TbsCertificate {
            version: Version::V3,
            serial_number: SerialNumber::from(1u8),
            signature: sig_alg.clone(),
            issuer: name.clone(),
            validity: Validity::from_now(Duration::from_secs(3600))?,
            subject: name,
            subject_public_key_info: spki,
            issuer_unique_id: None,
            subject_unique_id: None,
            extensions: None,
        },
        signature_algorithm: sig_alg,
        signature: BitString::from_bytes(&[0u8; 32])?,
    })
}

#[test]
fn emsa_pkcs1_v15_sha256_encodes_rfc8017_block() {
    let block = emsa_pkcs1_v15_sha256(b"");

    assert_eq!(&block[..2], &[0x00, 0x01]);
    assert_eq!(&block[2..204], &[0xff; 202]);
    assert_eq!(block[204], 0x00);
    assert_eq!(
        &block[205..224],
        &[
            0x30, 0x31, 0x30, 0x0d, 0x06, 0x09, 0x60, 0x86, 0x48, 0x01, 0x65, 0x03, 0x04, 0x02,
            0x01, 0x05, 0x00, 0x04, 0x20,
        ]
    );
    // SHA-256("") = e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855
    assert_eq!(
        &block[224..256],
        &[
            0xe3, 0xb0, 0xc4, 0x42, 0x98, 0xfc, 0x1c, 0x14, 0x9a, 0xfb, 0xf4, 0xc8, 0x99, 0x6f,
            0xb9, 0x24, 0x27, 0xae, 0x41, 0xe4, 0x64, 0x9b, 0x93, 0x4c, 0xa4, 0x95, 0x99, 0x1b,
            0x78, 0x52, 0xb8, 0x55,
        ]
    );
}

#[test]
fn sign_rejects_non_rsa_certificate() -> Result<(), Box<dyn std::error::Error>> {
    let cert = certificate_with_spki(SubjectPublicKeyInfoOwned {
        algorithm: AlgorithmIdentifierOwned {
            oid: ID_EC_PUBLIC_KEY,
            parameters: None,
        },
        subject_public_key: BitString::from_bytes(&[0x04; 65])?,
    })?;

    assert!(matches!(
        sign(&cert, b"manifest"),
        Err(SignError::NotRsaAlgorithm(oid)) if oid == ID_EC_PUBLIC_KEY
    ));
    Ok(())
}

#[test]
fn sign_rejects_malformed_rsa_public_key() -> Result<(), Box<dyn std::error::Error>> {
    let cert = certificate_with_spki(SubjectPublicKeyInfoOwned {
        algorithm: AlgorithmIdentifierOwned {
            oid: RSA_ENCRYPTION,
            parameters: Some(x509_cert::der::Any::null()),
        },
        subject_public_key: BitString::from_bytes(&[0xde, 0xad, 0xbe, 0xef])?,
    })?;

    assert!(matches!(
        sign(&cert, b"manifest"),
        Err(SignError::MalformedKey(_))
    ));
    Ok(())
}

#[test]
fn sign_rejects_non_2048_bit_rsa_certificate() -> Result<(), Box<dyn std::error::Error>> {
    let mut modulus = [0x11; 128];
    modulus[0] = 0x80;
    let cert = certificate_with_spki(rsa_spki(&modulus)?)?;

    assert!(matches!(
        sign(&cert, b"manifest"),
        Err(SignError::UnsupportedKeySize { bits: 1024 })
    ));
    Ok(())
}

#[test]
fn sign_selects_matching_yubikey_and_leaves_all_cards_connected(
) -> Result<(), Box<dyn std::error::Error>> {
    let mut expected_modulus = [0xaa; RSA_2048_BYTES];
    expected_modulus[0] = 0xb8;
    let mut other_modulus = [0x55; RSA_2048_BYTES];
    other_modulus[0] = 0x99;

    let expected_spki = rsa_spki(&expected_modulus)?;
    let expected = rsa_2048_key(&expected_spki)?;
    let (other_card, other_log) = FakeCard::new(
        111,
        Ok(Some(rsa_spki(&other_modulus)?)),
        Err(yubikey::Error::GenericError),
    );
    let expected_sig = vec![0x42; RSA_2048_BYTES];
    let (matching_card, matching_log) =
        FakeCard::new(222, Ok(Some(expected_spki)), Ok(expected_sig.clone()));

    let readers: Vec<FakeReader> = vec![
        (
            "Empty Reader".into(),
            Box::new(|| {
                Err(yubikey::Error::PcscError {
                    inner: Some(pcsc::Error::NoSmartcard),
                })
            }),
        ),
        ("YubiKey 111".into(), Box::new(move || Ok(other_card))),
        ("YubiKey 222".into(), Box::new(move || Ok(matching_card))),
    ];

    let signature = sign_with_readers(&expected, b"cert-sf", readers)?;

    assert_eq!(signature, expected_sig);
    assert_eq!(
        other_log.borrow().dispositions,
        vec![Disposition::LeaveCard]
    );
    assert_eq!(other_log.borrow().dropped_without_disconnect, 0);
    assert_eq!(other_log.borrow().signed_slot, None);
    assert_eq!(
        matching_log.borrow().dispositions,
        vec![Disposition::LeaveCard]
    );
    assert_eq!(matching_log.borrow().dropped_without_disconnect, 0);
    assert_eq!(matching_log.borrow().signed_slot, Some(SlotId::Signature));
    assert_eq!(
        matching_log.borrow().signed_input,
        Some(emsa_pkcs1_v15_sha256(b"cert-sf"))
    );
    Ok(())
}

#[test]
fn sign_returns_missing_key_and_leaves_non_matching_card_connected(
) -> Result<(), Box<dyn std::error::Error>> {
    let mut expected_modulus = [0xaa; RSA_2048_BYTES];
    expected_modulus[0] = 0xb8;
    let expected = rsa_2048_key(&rsa_spki(&expected_modulus)?)?;
    let (empty_slot_card, log) = FakeCard::new(333, Ok(None), Err(yubikey::Error::GenericError));

    let result = sign_with_readers(
        &expected,
        b"cert-sf",
        vec![("YubiKey 333".into(), move || Ok(empty_slot_card))],
    );

    assert!(matches!(result, Err(SignError::MissingKey)));
    assert_eq!(log.borrow().dispositions, vec![Disposition::LeaveCard]);
    assert_eq!(log.borrow().dropped_without_disconnect, 0);
    Ok(())
}

#[test]
fn sign_reports_busy_when_reader_is_exclusively_locked() -> Result<(), Box<dyn std::error::Error>> {
    let mut expected_modulus = [0xaa; RSA_2048_BYTES];
    expected_modulus[0] = 0xb8;
    let expected = rsa_2048_key(&rsa_spki(&expected_modulus)?)?;

    let result = sign_with_readers(
        &expected,
        b"cert-sf",
        vec![("Locked YubiKey".into(), || -> yubikey::Result<FakeCard> {
            Err(yubikey::Error::PcscError {
                inner: Some(pcsc::Error::SharingViolation),
            })
        })],
    );

    assert!(matches!(result, Err(SignError::Busy(_))));
    Ok(())
}

#[test]
fn sign_leaves_card_connected_when_metadata_fails() -> Result<(), Box<dyn std::error::Error>> {
    let mut expected_modulus = [0xaa; RSA_2048_BYTES];
    expected_modulus[0] = 0xb8;
    let expected = rsa_2048_key(&rsa_spki(&expected_modulus)?)?;
    let (card, log) = FakeCard::new(
        444,
        Err(yubikey::Error::PcscError {
            inner: Some(pcsc::Error::RemovedCard),
        }),
        Err(yubikey::Error::GenericError),
    );

    let result = sign_with_readers(
        &expected,
        b"cert-sf",
        vec![("YubiKey 444".into(), move || Ok(card))],
    );

    assert!(matches!(
        result,
        Err(SignError::Metadata { serial: 444, .. })
    ));
    assert_eq!(log.borrow().dispositions, vec![Disposition::LeaveCard]);
    assert_eq!(log.borrow().dropped_without_disconnect, 0);
    Ok(())
}

#[test]
fn sign_maps_authentication_error_and_leaves_card_connected(
) -> Result<(), Box<dyn std::error::Error>> {
    let mut expected_modulus = [0xaa; RSA_2048_BYTES];
    expected_modulus[0] = 0xb8;
    let expected_spki = rsa_spki(&expected_modulus)?;
    let expected = rsa_2048_key(&expected_spki)?;
    let (card, log) = FakeCard::new(
        555,
        Ok(Some(expected_spki)),
        Err(yubikey::Error::AuthenticationError),
    );

    let result = sign_with_readers(
        &expected,
        b"cert-sf",
        vec![("YubiKey 555".into(), move || Ok(card))],
    );

    assert!(matches!(
        result,
        Err(SignError::NotAuthorized { serial: 555 })
    ));
    assert_eq!(log.borrow().dispositions, vec![Disposition::LeaveCard]);
    assert_eq!(log.borrow().dropped_without_disconnect, 0);
    Ok(())
}

#[test]
fn sign_rejects_wrong_signature_length_and_leaves_card_connected(
) -> Result<(), Box<dyn std::error::Error>> {
    let mut expected_modulus = [0xaa; RSA_2048_BYTES];
    expected_modulus[0] = 0xb8;
    let expected_spki = rsa_spki(&expected_modulus)?;
    let expected = rsa_2048_key(&expected_spki)?;
    let (card, log) = FakeCard::new(666, Ok(Some(expected_spki)), Ok(vec![0x01; 128]));

    let result = sign_with_readers(
        &expected,
        b"cert-sf",
        vec![("YubiKey 666".into(), move || Ok(card))],
    );

    assert!(matches!(
        result,
        Err(SignError::SignatureLength {
            expected: 256,
            actual: 128,
        })
    ));
    assert_eq!(log.borrow().dispositions, vec![Disposition::LeaveCard]);
    assert_eq!(log.borrow().dropped_without_disconnect, 0);
    Ok(())
}

#[test]
fn leave_card_guard_suppresses_reset_drop_when_disconnect_fails() {
    let (card, log) = FakeCard::new(777, Ok(None), Err(yubikey::Error::GenericError));
    let card = card.with_disconnect_error(yubikey::Error::PcscError {
        inner: Some(pcsc::Error::RemovedCard),
    });

    drop(LeaveCardGuard::new(card));

    assert_eq!(log.borrow().dispositions, vec![Disposition::LeaveCard]);
    assert_eq!(log.borrow().dropped_without_disconnect, 0);
}
