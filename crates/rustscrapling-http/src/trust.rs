//! Which roots the TCP client checks server certificates against.
//!
//! `wreq` is built without its bundled roots, so BoringSSL reads the
//! OpenSSL-style default paths. Windows has none, which would leave every HTTPS
//! request there failing verification. On Windows the roots are the ones in the
//! Windows certificate store plus Mozilla's, because Windows fills its store
//! only as roots are first needed.

use wreq::tls::trust::{CertStore, CertStoreBuilder};

use crate::{ErrorKind, HttpError};

/// A store holding the platform's roots, for a caller to add a CA bundle to.
#[cfg(not(windows))]
pub(crate) fn platform_roots() -> CertStoreBuilder {
    CertStore::builder().set_default_paths()
}

#[cfg(windows)]
pub(crate) fn platform_roots() -> CertStoreBuilder {
    let native = rustls_native_certs::load_native_certs().certs;
    CertStore::builder()
        .add_der_certs(
            webpki_root_certs::TLS_SERVER_ROOT_CERTS
                .iter()
                .map(|cert| cert.as_ref()),
        )
        .add_der_certs(native.iter().map(|cert| cert.as_ref()))
}

/// The store a client without a CA bundle needs, when BoringSSL's own default
/// would trust nothing; `None` where the default works.
pub(crate) fn default_store() -> Result<Option<CertStore>, HttpError> {
    if !cfg!(windows) {
        return Ok(None);
    }
    static STORE: std::sync::OnceLock<Option<CertStore>> = std::sync::OnceLock::new();
    STORE
        .get_or_init(|| platform_roots().build().ok())
        .clone()
        .map(Some)
        .ok_or_else(|| {
            HttpError::new(
                ErrorKind::Tls,
                "could not load the trusted root certificates",
            )
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_roots_are_replaced_only_on_windows() {
        let store = default_store().expect("the roots load");
        assert_eq!(store.is_some(), cfg!(windows));
    }
}
