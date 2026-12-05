use std::io::{Error, ErrorKind};

pub(crate) fn install_http_provider() {
    if rustls::crypto::CryptoProvider::get_default().is_none() {
        let _ = dg_xch_core::ssl::default_provider().install_default();
    }
}

pub(crate) fn client_builder() -> reqwest::ClientBuilder {
    // reqwest's rustls-no-provider backend requires an installed provider,
    // even for a client which will only send plain HTTP requests.
    #[cfg(not(feature = "aws-lc"))]
    install_http_provider();
    reqwest::Client::builder()
}

pub(crate) fn default_client() -> reqwest::Client {
    client_builder().build().expect("default HTTP client")
}

pub async fn bounded_body(mut response: reqwest::Response, limit: usize) -> Result<Vec<u8>, Error> {
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(Error::other)? {
        if chunk.len() > limit.saturating_sub(body.len()) {
            return Err(Error::new(
                ErrorKind::InvalidData,
                "HTTP response exceeds byte limit",
            ));
        }
        body.try_reserve(chunk.len()).map_err(Error::other)?;
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}
