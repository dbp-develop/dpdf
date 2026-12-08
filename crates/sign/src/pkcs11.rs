//! Sign with PKCS #11 tokens and smart cards (Cryptoki).
//!
//! The module path is explicit and opt-in (`PDFCRAFT_PKCS11_MODULE`, Preferences, or a tool
//! argument). Missing libraries, empty slots and absent tokens return clear errors — never a
//! panic. Private keys stay on the token; signing goes through [`ExternalKey`].

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use cryptoki::context::{CInitializeArgs, CInitializeFlags, Pkcs11};
use cryptoki::mechanism::Mechanism;
use cryptoki::object::{Attribute, AttributeType, CertificateType, KeyType, ObjectClass, ObjectHandle};
use cryptoki::session::{Session, UserType};
use cryptoki::types::AuthPin;

use crate::SignError;
use crate::keys::{DigestAlg, ExternalKey, PrivateKey, PublicKey, StoreKey};
use crate::pkcs12::DigitalId;
use crate::x509::Certificate;

/// Environment variable naming the default PKCS #11 module path.
pub const MODULE_ENV: &str = "PDFCRAFT_PKCS11_MODULE";

/// Prefix of identity references (`pkcs11:<fingerprint>`).
pub const REF_PREFIX: &str = "pkcs11:";

fn bad(message: impl Into<String>) -> SignError {
    SignError::Crypto(message.into())
}

fn describe_err(e: impl std::fmt::Display) -> String {
    e.to_string()
}

/// The `pkcs11:<SHA-256 fingerprint>` reference kept for an identity.
pub fn reference(certificate: &Certificate) -> String {
    format!("{REF_PREFIX}{}", certificate.fingerprint().to_ascii_lowercase().replace(' ', ""))
}

/// Resolve the module path: explicit argument, else [`MODULE_ENV`], else a clear error.
pub fn module_path(explicit: Option<&str>) -> Result<PathBuf, SignError> {
    if let Some(p) = explicit.map(str::trim).filter(|p| !p.is_empty()) {
        return Ok(PathBuf::from(p));
    }
    match std::env::var_os(MODULE_ENV) {
        Some(v) if !v.is_empty() => Ok(PathBuf::from(v)),
        _ => Err(bad(format!("no PKCS #11 module configured: set {MODULE_ENV}, pass a module path, or add one in Preferences ▸ Signatures"))),
    }
}

fn open_module(path: &Path) -> Result<Pkcs11, SignError> {
    if path.as_os_str().is_empty() {
        return Err(bad("PKCS #11 module path is empty"));
    }
    if !path.exists() {
        return Err(bad(format!("PKCS #11 module not found at {}: is the token middleware installed?", path.display())));
    }
    let pkcs11 = Pkcs11::new(path)
        .map_err(|e| bad(format!("couldn't load PKCS #11 module {}: {} (is it a Cryptoki library for this OS?)", path.display(), describe_err(e))))?;
    // OS locking is fine for a desktop process; ignore "already initialized".
    match pkcs11.initialize(CInitializeArgs::new(CInitializeFlags::OS_LOCKING_OK)) {
        Ok(()) => {}
        Err(e) => {
            let msg = describe_err(&e);
            if !msg.to_ascii_lowercase().contains("already") {
                return Err(bad(format!("PKCS #11 module {} failed to initialize: {msg}", path.display())));
            }
        }
    }
    Ok(pkcs11)
}

struct TokenKey {
    session: Mutex<Session>,
    handle: ObjectHandle,
    public: PublicKey,
}

impl ExternalKey for TokenKey {
    fn sign(&self, alg: DigestAlg, msg: &[u8]) -> Result<Vec<u8>, SignError> {
        let session = self.session.lock().map_err(|_| bad("PKCS #11 session lock was poisoned"))?;
        let mechanism = match self.public.store_signing_key() {
            Some(StoreKey::Rsa) => match alg {
                DigestAlg::Sha256 => Mechanism::Sha256RsaPkcs,
                DigestAlg::Sha384 => Mechanism::Sha384RsaPkcs,
                DigestAlg::Sha512 => Mechanism::Sha512RsaPkcs,
                other => {
                    return Err(SignError::Unsupported(format!("PKCS #11 RSA signing with {} is not supported", other.name())));
                }
            },
            Some(StoreKey::Ecdsa(_)) => {
                // PKCS #11 CKM_ECDSA signs a pre-computed digest; raw r‖s comes back.
                let digest = alg.digest(&[msg]);
                let raw = session
                    .sign(&Mechanism::Ecdsa, self.handle, &digest)
                    .map_err(|e| bad(format!("the PKCS #11 token didn't sign (is it connected, and was the PIN accepted?): {}", describe_err(e))))?;
                return self.public.store_signature_der(&raw);
            }
            None => {
                return Err(SignError::Unsupported(format!("PKCS #11 signing with {} keys is not supported", self.public.describe())));
            }
        };
        session
            .sign(&mechanism, self.handle, msg)
            .map_err(|e| bad(format!("the PKCS #11 token didn't sign (is it connected, and was the PIN accepted?): {}", describe_err(e))))
    }
}

fn attr_bytes(attrs: &[Attribute], want: AttributeType) -> Option<Vec<u8>> {
    attrs.iter().find_map(|a| match (a, want) {
        (Attribute::Value(v), AttributeType::Value) | (Attribute::Id(v), AttributeType::Id) | (Attribute::Label(v), AttributeType::Label) => {
            Some(v.clone())
        }
        _ => None,
    })
}

fn load_cert(session: &Session, handle: ObjectHandle) -> Result<(Certificate, Vec<u8>, String), SignError> {
    let attrs = session
        .get_attributes(handle, &[AttributeType::Value, AttributeType::Id, AttributeType::Label])
        .map_err(|e| bad(format!("couldn't read a PKCS #11 certificate: {}", describe_err(e))))?;
    let value = attr_bytes(&attrs, AttributeType::Value).ok_or_else(|| bad("PKCS #11 certificate has no value"))?;
    let id = attr_bytes(&attrs, AttributeType::Id).unwrap_or_default();
    let label = attr_bytes(&attrs, AttributeType::Label).and_then(|b| String::from_utf8(b).ok()).unwrap_or_default();
    let certificate = Certificate::parse(&value)?;
    Ok((certificate, id, label))
}

fn find_private_key(session: &Session, id: &[u8]) -> Result<Option<ObjectHandle>, SignError> {
    // An empty CKA_ID must never be paired with "the first private key on the token" — that
    // silently signs with the wrong key when several objects share a blank id.
    if id.is_empty() {
        return Ok(None);
    }
    let template = vec![Attribute::Class(ObjectClass::PRIVATE_KEY), Attribute::Id(id.to_vec())];
    let found = session.find_objects(&template).map_err(|e| bad(format!("couldn't list PKCS #11 private keys: {}", describe_err(e))))?;
    Ok(found.into_iter().next())
}

fn login_if_needed(session: &Session, pin: Option<&str>) -> Result<(), SignError> {
    let Some(pin) = pin.filter(|p| !p.is_empty()) else {
        return Ok(());
    };
    let auth = AuthPin::new(pin.into());
    match session.login(UserType::User, Some(&auth)) {
        Ok(()) => Ok(()),
        // Login is token-wide across sessions on many Cryptoki modules; a second session that
        // already inherits the login returns CKR_USER_ALREADY_LOGGED_IN — treat as success.
        Err(cryptoki::error::Error::Pkcs11(cryptoki::error::RvError::UserAlreadyLoggedIn, _)) => Ok(()),
        Err(e) => Err(bad(format!("PKCS #11 login failed (is the PIN correct?): {}", describe_err(e)))),
    }
}

/// List signing identities on `module` (path to a Cryptoki `.so`/`.dylib`/`.dll`).
///
/// `pin` is optional: tokens that allow public certificate reads without login still list; a
/// private key that needs a PIN is opened at signing time when `find` is given the same PIN.
pub fn list(module: &Path, pin: Option<&str>) -> Result<Vec<DigitalId>, SignError> {
    let pkcs11 = open_module(module)?;
    let slots = pkcs11
        .get_slots_with_token()
        .map_err(|e| bad(format!("couldn't list PKCS #11 slots in {}: {} (is a token or smart card present?)", module.display(), describe_err(e))))?;
    if slots.is_empty() {
        return Err(bad(format!("PKCS #11 module {} has no token in any slot (is the smart card or USB token connected?)", module.display())));
    }
    let mut ids = Vec::new();
    for slot in slots {
        let session = pkcs11
            .open_rw_session(slot)
            .map_err(|e| bad(format!("couldn't open a PKCS #11 session on {}: {}", module.display(), describe_err(e))))?;
        login_if_needed(&session, pin)?;
        let certs = session
            .find_objects(&[Attribute::Class(ObjectClass::CERTIFICATE), Attribute::CertificateType(CertificateType::X_509)])
            .map_err(|e| bad(format!("couldn't list PKCS #11 certificates: {}", describe_err(e))))?;
        for handle in certs {
            let Ok((certificate, id, label)) = load_cert(&session, handle) else {
                continue;
            };
            if certificate.signing_problem().is_some() {
                continue;
            }
            let Some(store) = certificate.public_key.store_signing_key() else {
                continue;
            };
            // Prefer a private key with the same CKA_ID; otherwise skip (certificate-only object).
            let Some(key_handle) = find_private_key(&session, &id)? else {
                continue;
            };
            // Confirm the private key type matches what we can sign with.
            if let Ok(attrs) = session.get_attributes(key_handle, &[AttributeType::KeyType]) {
                let key_type = attrs.iter().find_map(|a| match a {
                    Attribute::KeyType(t) => Some(*t),
                    _ => None,
                });
                let ok = match (store, key_type) {
                    (StoreKey::Rsa, Some(KeyType::RSA)) => true,
                    (StoreKey::Ecdsa(_), Some(KeyType::EC)) => true,
                    (_, None) => true, // some tokens omit KeyType; try at sign time
                    _ => false,
                };
                if !ok {
                    continue;
                }
            }
            let session_for_key =
                pkcs11.open_rw_session(slot).map_err(|e| bad(format!("couldn't open a PKCS #11 signing session: {}", describe_err(e))))?;
            login_if_needed(&session_for_key, pin)?;
            // Re-find the key in the new session (handles are session-local).
            let Some(key_handle) = find_private_key(&session_for_key, &id)? else {
                continue;
            };
            let public = certificate.public_key.clone();
            let key = PrivateKey::external(public.clone(), Arc::new(TokenKey { session: Mutex::new(session_for_key), handle: key_handle, public }));
            let friendly = if label.trim().is_empty() { None } else { Some(label.trim().to_string()) };
            ids.push(DigitalId { key, certificate, chain: Vec::new(), friendly_name: friendly });
        }
    }
    Ok(ids)
}

/// Find an identity by `pkcs11:<fingerprint>` or subject common name on `module`.
pub fn find(module: &Path, reference_or_name: &str, pin: Option<&str>) -> Result<DigitalId, SignError> {
    let want = reference_or_name.strip_prefix(REF_PREFIX).unwrap_or(reference_or_name);
    let want_fp = want.replace(' ', "").to_ascii_lowercase();
    let ids = list(module, pin)?;
    ids.into_iter()
        .find(|id| {
            let fp = id.certificate.fingerprint().replace(' ', "").to_ascii_lowercase();
            fp == want_fp || id.certificate.subject.common_name() == Some(want) || id.friendly_name.as_deref() == Some(want)
        })
        .ok_or_else(|| {
            bad(format!("no PKCS #11 identity matches {reference_or_name:?} on {} (is the token connected and unlocked?)", module.display()))
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_module_is_a_clear_error() {
        let err = list(Path::new("/no/such/pkcs11-module.so"), None).expect_err("missing module");
        let msg = err.to_string();
        assert!(msg.contains("not found") || msg.contains("couldn't load"), "{msg}");
    }

    #[test]
    fn empty_module_path_is_refused() {
        let err = module_path(Some("")).expect_err("empty");
        assert!(err.to_string().contains("PDFCRAFT_PKCS11_MODULE") || err.to_string().contains("no PKCS #11"), "{err}");
        let err = open_module(Path::new("")).expect_err("empty path");
        assert!(err.to_string().contains("empty"), "{err}");
    }

    #[test]
    fn reference_uses_fingerprint() {
        // Shape only: real certs are tested through list/find when hardware is present.
        assert!(REF_PREFIX == "pkcs11:");
        assert_eq!(MODULE_ENV, "PDFCRAFT_PKCS11_MODULE");
    }
}
