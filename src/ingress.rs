use anyhow::{Context, Result, ensure};
use hyper::http::{HeaderMap, header};
use rustls::{
    ClientConfig, RootCertStore,
    client::verify_server_name,
    pki_types::{CertificateDer, PrivateKeyDer, ServerName, pem::PemObject},
    server::ParsedCertificate,
    sign::CertifiedKey,
};
use tokio::io::{AsyncRead, AsyncWrite};

pub(crate) const TUNNEL: &str = "remu-tcp";

pub(crate) trait ProxyIo: AsyncRead + AsyncWrite + Unpin + Send + 'static {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send + 'static> ProxyIo for T {}
pub(crate) type Stream = Box<dyn ProxyIo>;

pub(crate) fn has_token(headers: &HeaderMap, name: header::HeaderName, token: &str) -> bool {
    headers.get_all(name).iter().any(|value| {
        value.to_str().is_ok_and(|text| {
            text.split(',')
                .any(|word| word.trim().eq_ignore_ascii_case(token))
        })
    })
}

pub(crate) fn upgraded(headers: &HeaderMap, protocol: &str) -> bool {
    has_token(headers, header::CONNECTION, "upgrade")
        && headers
            .get(header::UPGRADE)
            .is_some_and(|value| value.as_bytes().eq_ignore_ascii_case(protocol.as_bytes()))
}

pub(crate) fn tls_client(alpn: &[&[u8]], ca: Option<&str>) -> Result<ClientConfig> {
    let mut roots = RootCertStore::from_iter(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    if let Some(pem) = ca {
        for cert in certificates(pem)? {
            roots.add(cert).context("invalid backend CA certificate")?;
        }
    }
    let mut config =
        ClientConfig::builder_with_provider(rustls::crypto::aws_lc_rs::default_provider().into())
            .with_safe_default_protocol_versions()?
            .with_root_certificates(roots)
            .with_no_client_auth();
    config.alpn_protocols = alpn.iter().map(|protocol| protocol.to_vec()).collect();
    Ok(config)
}

pub(crate) fn certificates(pem: &str) -> Result<Vec<CertificateDer<'static>>> {
    let chain = CertificateDer::pem_slice_iter(pem.as_bytes())
        .collect::<Result<Vec<_>, _>>()
        .context("invalid certificate PEM")?;
    ensure!(!chain.is_empty(), "certificate PEM is empty");
    for cert in &chain {
        ParsedCertificate::try_from(cert).context("invalid X.509 certificate")?;
    }
    Ok(chain)
}

pub(crate) fn signing_key(cert: &str, key: &str) -> Result<CertifiedKey> {
    let chain = certificates(cert)?;
    let key = PrivateKeyDer::from_pem_slice(key.as_bytes()).context("invalid private key PEM")?;
    let signing =
        CertifiedKey::from_der(chain, key, &rustls::crypto::aws_lc_rs::default_provider())
            .context("invalid certificate or private key")?;
    signing
        .keys_match()
        .context("certificate and private key do not match")?;
    Ok(signing)
}

pub(crate) fn check_name(key: &CertifiedKey, domain: &str) -> Result<()> {
    let cert = ParsedCertificate::try_from(&key.cert[0])?;
    let name = ServerName::try_from(domain)?;
    verify_server_name(&cert, &name).context("certificate does not cover the ingress domain")
}
