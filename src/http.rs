//! The one shared HTTP client construction point.
//!
//! Every `reqwest::Client` in the harness is built here so TLS trust
//! is configured exactly once. The trust store is the UNION of:
//!
//! - the bundled Mozilla webpki roots (reqwest's `rustls-tls`
//!   default — always present, so a bare container with an empty OS
//!   store keeps working), and
//! - the operating system's native root store, loaded with
//!   `rustls-native-certs` and merged in via `add_root_certificate`.
//!
//! The native half matters on machines whose OS store carries a root
//! the webpki bundle does not — classically a corporate
//! TLS-inspection proxy CA installed by SSO/MDM tooling. With
//! webpki-only roots, the TLS handshake to e.g.
//! `console.anthropic.com` dies with an invalid-peer-certificate
//! (UnknownIssuer) error and `oah auth login` fails at the token
//! exchange even though the browser on the same machine is fine.
//!
//! Loading is best-effort and never fatal: roots that fail to load
//! or parse are skipped and counted (see [`native_roots_added`] /
//! [`native_roots_skipped`]), and the webpki roots still apply.

use std::sync::OnceLock;

struct NativeRoots {
    certs: Vec<reqwest::Certificate>,
    skipped: usize,
}

fn native_roots() -> &'static NativeRoots {
    static ROOTS: OnceLock<NativeRoots> = OnceLock::new();
    ROOTS.get_or_init(|| {
        let result = rustls_native_certs::load_native_certs();
        let mut certs = Vec::new();
        let mut skipped = result.errors.len();
        for cert in &result.certs {
            match reqwest::Certificate::from_der(cert.as_ref()) {
                Ok(parsed) => certs.push(parsed),
                Err(_) => skipped += 1,
            }
        }
        NativeRoots { certs, skipped }
    })
}

/// How many native OS root certificates were loaded and merged into
/// the shared client's trust store. Exposed for diagnostics and
/// tests: on a normal desktop this is well over zero; on a bare
/// container it may legitimately be zero (webpki roots still apply).
pub fn native_roots_added() -> usize {
    native_roots().certs.len()
}

/// How many native roots were skipped because the platform loader
/// reported an error or the certificate failed to parse.
pub fn native_roots_skipped() -> usize {
    native_roots().skipped
}

/// A `ClientBuilder` preconfigured with webpki ∪ native roots.
/// Callers may layer their own settings (timeouts etc.) on top.
pub fn client_builder() -> reqwest::ClientBuilder {
    let mut builder = reqwest::Client::builder();
    for cert in &native_roots().certs {
        builder = builder.add_root_certificate(cert.clone());
    }
    builder
}

/// Build the shared client. Construction with merged roots is not
/// expected to fail; if it ever does, fall back to the plain default
/// client (webpki roots only) rather than taking the whole harness
/// down — a login attempt will then surface the real TLS error.
pub fn client() -> reqwest::Client {
    client_builder()
        .build()
        .unwrap_or_else(|_| reqwest::Client::new())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shared_client_constructs() {
        // Construction must succeed and be reusable (pooled) — this
        // is the builder every subsystem now goes through.
        let a = client();
        let b = client_builder().build().expect("builder builds");
        drop((a, b));
    }

    #[test]
    fn native_roots_loading_path_executes() {
        // The loading path must run and report a count. On this
        // machine (and any normal desktop/server) the OS store is
        // populated, so the count is positive. We do NOT assert a
        // specific number: store contents vary by machine, and a
        // bare container may legitimately report zero.
        let added = native_roots_added();
        let _skipped = native_roots_skipped();
        assert!(
            added > 0,
            "expected the OS native root store to yield certificates on this machine, got 0"
        );
    }
}
