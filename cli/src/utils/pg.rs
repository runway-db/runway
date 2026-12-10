//! Postgres connections, with TLS settings read the way libpq reads them.
//!
//! The `postgres` crate understands `sslmode` only as `disable`, `prefer` or
//! `require`, and rejects `verify-ca`, `verify-full` and `sslrootcert`. So the
//! CLI takes the TLS settings out of the URL (or `key=value` string) itself,
//! falls back to `PGSSLMODE` and `PGSSLROOTCERT`, and passes the rest on.
//!
//! - `disable`: no TLS.
//! - `allow`, `prefer` (the default): TLS if the server offers it, without
//!   checking its certificate. (`allow` tries TLS first, unlike libpq.)
//! - `require`: TLS, without checking the certificate, unless a root
//!   certificate is given (or `~/.postgresql/root.crt` exists): then as
//!   `verify-ca`.
//! - `verify-ca`: the certificate must chain to a trusted root.
//! - `verify-full`: that, and it must name the host.
//!
//! The roots are `sslrootcert`'s file, or with `sslrootcert=system` or none
//! given, the operating system's. (libpq requires a root file for the verify
//! modes unless it's `system`.)

use runway::migrate::adapter::DbError;
use rustls::client::WebPkiServerVerifier;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::{CryptoProvider, WebPkiSupportedAlgorithms};
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{CertificateError, DigitallySignedStruct, RootCertStore, SignatureScheme};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio_postgres_rustls::MakeRustlsConnect;

/// Where and how to connect.
pub struct Target {
    pub config: postgres::Config,
    tls: MakeRustlsConnect,
}

impl Target {
    pub fn parse(url: &str) -> Result<Self, String> {
        let (rest, settings) = split_tls(url)?;
        let mut config: postgres::Config = rest
            .parse()
            .map_err(|e| format!("invalid Postgres URL: {e}"))?;
        let tls = Tls::resolve(settings, Env::process())?;
        config.ssl_mode(tls.ssl_mode());
        let tls = MakeRustlsConnect::new(tls.client_config()?);
        Ok(Self { config, tls })
    }

    pub fn connect(&self) -> Result<postgres::Client, String> {
        self.connect_to(&self.config)
    }

    /// Connect with other settings (another database), the same TLS.
    pub fn connect_to(&self, config: &postgres::Config) -> Result<postgres::Client, String> {
        config
            .connect(self.tls.clone())
            .map_err(|e| format!("can't connect to Postgres: {}", DbError::new(e)))
    }
}

/// Connect to a Postgres URL.
pub fn connect(url: &str) -> Result<postgres::Client, String> {
    Target::parse(url)?.connect()
}

/// The TLS settings found in a URL.
#[derive(Debug, Default, PartialEq, Eq)]
struct Settings {
    sslmode: Option<String>,
    sslrootcert: Option<String>,
}

/// Take the TLS settings out of a URL or `key=value` string, returning the
/// rest. Client certificates are refused: they aren't supported yet.
fn split_tls(url: &str) -> Result<(String, Settings), String> {
    let mut settings = Settings::default();
    let mut take = |key: &str, value: String| -> Result<bool, String> {
        match key {
            "sslmode" => settings.sslmode = Some(value),
            "sslrootcert" => settings.sslrootcert = Some(value),
            "sslcert" | "sslkey" | "sslpassword" => {
                return Err(format!("{key}: client certificates aren't supported yet"));
            }
            _ => return Ok(false),
        }
        Ok(true)
    };
    let lower = url.to_ascii_lowercase();
    let rest = if lower.starts_with("postgres://") || lower.starts_with("postgresql://") {
        let Some((base, query)) = url.split_once('?') else {
            return Ok((url.to_string(), settings));
        };
        let mut kept = Vec::new();
        for pair in query.split('&').filter(|p| !p.is_empty()) {
            let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
            if !take(&percent_decode(key)?, percent_decode(value)?)? {
                kept.push(pair);
            }
        }
        if kept.is_empty() {
            base.to_string()
        } else {
            format!("{base}?{}", kept.join("&"))
        }
    } else {
        let mut kept = Vec::new();
        for (key, value, raw) in keywords(url)? {
            if !take(&key, value)? {
                kept.push(raw);
            }
        }
        kept.join(" ")
    };
    Ok((rest, settings))
}

fn percent_decode(s: &str) -> Result<String, String> {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let hex = s
                .get(i + 1..i + 3)
                .and_then(|h| u8::from_str_radix(h, 16).ok())
                .ok_or_else(|| format!("invalid percent-encoding in `{s}`"))?;
            out.push(hex);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).map_err(|_| format!("`{s}` isn't UTF-8 once decoded"))
}

/// The `key=value` pairs of a libpq connection string: each key, its
/// unquoted value, and the pair's original text.
fn keywords(s: &str) -> Result<Vec<(String, String, &str)>, String> {
    let mut pairs = Vec::new();
    let mut chars = s.char_indices().peekable();
    loop {
        while chars.next_if(|(_, c)| c.is_whitespace()).is_some() {}
        let Some(&(start, _)) = chars.peek() else {
            break;
        };
        let mut key = String::new();
        while let Some((_, c)) = chars.next_if(|(_, c)| *c != '=' && !c.is_whitespace()) {
            key.push(c);
        }
        while chars.next_if(|(_, c)| c.is_whitespace()).is_some() {}
        if chars.next_if(|(_, c)| *c == '=').is_none() {
            return Err(format!(
                "missing `=` after `{key}` in the connection string"
            ));
        }
        while chars.next_if(|(_, c)| c.is_whitespace()).is_some() {}
        let mut value = String::new();
        let quoted = chars.next_if(|(_, c)| *c == '\'').is_some();
        let mut end = s.len();
        let mut closed = !quoted;
        while let Some((i, c)) = chars.next() {
            match c {
                '\\' => {
                    if let Some((_, escaped)) = chars.next() {
                        value.push(escaped);
                    }
                }
                '\'' if quoted => {
                    end = i + 1;
                    closed = true;
                    break;
                }
                c if c.is_whitespace() && !quoted => {
                    end = i;
                    break;
                }
                c => value.push(c),
            }
        }
        if !closed {
            return Err(format!("unterminated quote in `{key}`'s value"));
        }
        pairs.push((key, value, &s[start..end]));
    }
    Ok(pairs)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Mode {
    Disable,
    Allow,
    Prefer,
    Require,
    VerifyCa,
    VerifyFull,
}

impl Mode {
    fn parse(s: &str) -> Result<Self, String> {
        Ok(match s {
            "disable" => Self::Disable,
            "allow" => Self::Allow,
            "prefer" => Self::Prefer,
            "require" => Self::Require,
            "verify-ca" => Self::VerifyCa,
            "verify-full" => Self::VerifyFull,
            other => {
                return Err(format!(
                    "unknown sslmode `{other}` (disable, allow, prefer, require, verify-ca or verify-full)"
                ));
            }
        })
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Roots {
    System,
    File(PathBuf),
}

#[derive(Debug, PartialEq, Eq)]
enum Check {
    /// Encrypt, without checking the certificate.
    Nothing,
    /// The certificate chains to a root.
    Chain(Roots),
    /// That, and it names the host.
    Full(Roots),
}

/// What the TLS settings come to.
#[derive(Debug, PartialEq, Eq)]
struct Tls {
    mode: Mode,
    check: Check,
}

/// The environment libpq's TLS settings fall back to.
struct Env {
    sslmode: Option<String>,
    sslrootcert: Option<String>,
    /// `~/.postgresql/root.crt`, if it exists.
    default_root: Option<PathBuf>,
}

impl Env {
    fn process() -> Self {
        let var = |name| std::env::var(name).ok().filter(|v: &String| !v.is_empty());
        Self {
            sslmode: var("PGSSLMODE"),
            sslrootcert: var("PGSSLROOTCERT"),
            default_root: std::env::home_dir()
                .map(|home| home.join(".postgresql/root.crt"))
                .filter(|path| path.is_file()),
        }
    }
}

impl Tls {
    fn resolve(settings: Settings, env: Env) -> Result<Self, String> {
        let mode = match settings.sslmode.or(env.sslmode) {
            Some(mode) => Mode::parse(&mode)?,
            None => Mode::Prefer,
        };
        let root = settings
            .sslrootcert
            .or(env.sslrootcert)
            .map(|root| {
                if root == "system" {
                    Roots::System
                } else {
                    Roots::File(PathBuf::from(root))
                }
            })
            .or(env.default_root.map(Roots::File));
        let check = match mode {
            Mode::Disable | Mode::Allow | Mode::Prefer => Check::Nothing,
            Mode::Require => match root {
                Some(root) => Check::Chain(root),
                None => Check::Nothing,
            },
            Mode::VerifyCa => Check::Chain(root.unwrap_or(Roots::System)),
            Mode::VerifyFull => Check::Full(root.unwrap_or(Roots::System)),
        };
        Ok(Self { mode, check })
    }

    fn ssl_mode(&self) -> postgres::config::SslMode {
        use postgres::config::SslMode;
        match self.mode {
            Mode::Disable => SslMode::Disable,
            Mode::Allow | Mode::Prefer => SslMode::Prefer,
            Mode::Require | Mode::VerifyCa | Mode::VerifyFull => SslMode::Require,
        }
    }

    fn client_config(&self) -> Result<rustls::ClientConfig, String> {
        let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
        let verifier: Arc<dyn ServerCertVerifier> = match &self.check {
            Check::Nothing => Arc::new(NoCheck(provider.signature_verification_algorithms)),
            Check::Chain(roots) => Arc::new(ChainOnly(webpki(roots, &provider)?)),
            Check::Full(roots) => webpki(roots, &provider)?,
        };
        Ok(rustls::ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .map_err(|e| e.to_string())?
            .dangerous()
            .with_custom_certificate_verifier(verifier)
            .with_no_client_auth())
    }
}

fn webpki(
    roots: &Roots,
    provider: &Arc<CryptoProvider>,
) -> Result<Arc<WebPkiServerVerifier>, String> {
    let mut store = RootCertStore::empty();
    match roots {
        Roots::System => {
            let found = rustls_native_certs::load_native_certs();
            if found.certs.is_empty() {
                let why = found
                    .errors
                    .first()
                    .map(|e| format!(": {e}"))
                    .unwrap_or_default();
                return Err(format!(
                    "no trusted root certificates found on this system{why}; pass sslrootcert"
                ));
            }
            store.add_parsable_certificates(found.certs);
        }
        Roots::File(path) => {
            for cert in read_pem(path)? {
                store
                    .add(cert)
                    .map_err(|e| format!("sslrootcert {}: {e}", path.display()))?;
            }
        }
    }
    WebPkiServerVerifier::builder_with_provider(Arc::new(store), provider.clone())
        .build()
        .map_err(|e| e.to_string())
}

fn read_pem(path: &Path) -> Result<Vec<CertificateDer<'static>>, String> {
    let certs = CertificateDer::pem_file_iter(path)
        .and_then(|certs| certs.collect::<Result<Vec<_>, _>>())
        .map_err(|e| format!("sslrootcert {}: {e}", path.display()))?;
    if certs.is_empty() {
        return Err(format!(
            "sslrootcert {}: no certificates in it",
            path.display()
        ));
    }
    Ok(certs)
}

/// Accept any certificate (`prefer`, `require`), still checking that the
/// server holds its key.
#[derive(Debug)]
struct NoCheck(WebPkiSupportedAlgorithms);

impl ServerCertVerifier for NoCheck {
    fn verify_server_cert(
        &self,
        _end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(message, cert, dss, &self.0)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(message, cert, dss, &self.0)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.0.supported_schemes()
    }
}

/// Check the chain but not the name (`verify-ca`).
#[derive(Debug)]
struct ChainOnly(Arc<WebPkiServerVerifier>);

impl ServerCertVerifier for ChainOnly {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        server_name: &ServerName<'_>,
        ocsp_response: &[u8],
        now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        match self
            .0
            .verify_server_cert(end_entity, intermediates, server_name, ocsp_response, now)
        {
            Err(rustls::Error::InvalidCertificate(
                CertificateError::NotValidForName | CertificateError::NotValidForNameContext { .. },
            )) => Ok(ServerCertVerified::assertion()),
            other => other,
        }
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        self.0.verify_tls12_signature(message, cert, dss)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        self.0.verify_tls13_signature(message, cert, dss)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.0.supported_verify_schemes()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn split(url: &str) -> (String, Settings) {
        split_tls(url).unwrap()
    }

    fn settings(mode: Option<&str>, root: Option<&str>) -> Settings {
        Settings {
            sslmode: mode.map(str::to_string),
            sslrootcert: root.map(str::to_string),
        }
    }

    fn no_env() -> Env {
        Env {
            sslmode: None,
            sslrootcert: None,
            default_root: None,
        }
    }

    #[test]
    fn takes_tls_settings_out_of_urls() {
        assert_eq!(
            split(
                "postgres://u@db/app?sslmode=verify-full&sslrootcert=%2Fetc%2Fca.pem&application_name=x"
            ),
            (
                "postgres://u@db/app?application_name=x".to_string(),
                settings(Some("verify-full"), Some("/etc/ca.pem"))
            )
        );
        assert_eq!(
            split("postgresql://db/app?sslmode=require"),
            (
                "postgresql://db/app".to_string(),
                settings(Some("require"), None)
            )
        );
        assert_eq!(
            split("postgres://db/app"),
            ("postgres://db/app".to_string(), Settings::default())
        );
    }

    #[test]
    fn takes_tls_settings_out_of_keyword_strings() {
        assert_eq!(
            split("host=db  sslmode = verify-ca sslrootcert='/my certs/ca.pem' password='a\\'b c'"),
            (
                "host=db password='a\\'b c'".to_string(),
                settings(Some("verify-ca"), Some("/my certs/ca.pem"))
            )
        );
        assert!(split_tls("host=db sslmode='require").is_err());
        assert!(split_tls("host").is_err());
    }

    #[test]
    fn refuses_client_certificates() {
        let err = split_tls("postgres://db/app?sslcert=c.pem").unwrap_err();
        assert!(err.contains("client certificates"), "{err}");
    }

    #[test]
    fn modes_come_out_as_libpq_has_them() {
        let resolve = |mode, root, env| Tls::resolve(settings(mode, root), env).unwrap();
        assert_eq!(
            resolve(None, None, no_env()),
            Tls {
                mode: Mode::Prefer,
                check: Check::Nothing
            }
        );
        assert_eq!(
            resolve(Some("require"), None, no_env()).check,
            Check::Nothing
        );
        assert_eq!(
            resolve(Some("require"), Some("ca.pem"), no_env()).check,
            Check::Chain(Roots::File("ca.pem".into()))
        );
        let with_root_crt = Env {
            default_root: Some("/home/u/.postgresql/root.crt".into()),
            ..no_env()
        };
        assert_eq!(
            resolve(Some("require"), None, with_root_crt).check,
            Check::Chain(Roots::File("/home/u/.postgresql/root.crt".into()))
        );
        assert_eq!(
            resolve(Some("verify-ca"), None, no_env()).check,
            Check::Chain(Roots::System)
        );
        assert_eq!(
            resolve(Some("verify-full"), Some("system"), no_env()).check,
            Check::Full(Roots::System)
        );
        let from_env = Env {
            sslmode: Some("verify-full".into()),
            sslrootcert: Some("env.pem".into()),
            default_root: None,
        };
        assert_eq!(
            resolve(None, None, from_env).check,
            Check::Full(Roots::File("env.pem".into()))
        );
        assert!(Tls::resolve(settings(Some("strict"), None), no_env()).is_err());
    }
}
