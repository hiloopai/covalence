//! SigV4 signatures with S3's path rules: the escaped object path is signed
//! exactly once and its segments are preserved.

use std::time::{Duration, SystemTime};

use aws_sigv4::{
    http_request::{
        self, PayloadChecksumKind, PercentEncodingMode, SignableBody, SignableRequest,
        SignatureLocation, SigningInstructions, SigningSettings, UriPathNormalizationMode,
    },
    sign::v4,
};
use covalence_lib_error::snafu::ResultExt;

use crate::{Credentials, Error, S3Kv, SigningParametersSnafu, SigningSnafu};

/// Where a signature goes.
pub(crate) enum Location {
    /// In headers, with an `x-amz-content-sha256` header for the payload.
    Headers,
    /// In the query, valid for the given time, without a payload header.
    Query(Duration),
}

/// Sign a request to S3 in `region` at `time`.
///
/// `url` must already be escaped, and `headers` are the headers to sign
/// besides `host`, which is always signed.
#[allow(clippy::too_many_arguments)]
pub(crate) fn sign(
    credentials: &Credentials,
    region: &str,
    method: &str,
    url: &str,
    headers: &[(&str, &str)],
    body: SignableBody<'_>,
    time: SystemTime,
    location: Location,
) -> Result<SigningInstructions, Error> {
    let identity = aws_credential_types::Credentials::new(
        credentials.key(),
        credentials.secret(),
        credentials.token().map(str::to_owned),
        None,
        "covalence-kv-s3",
    )
    .into();
    let mut settings = SigningSettings::default();
    settings.percent_encoding_mode = PercentEncodingMode::Single;
    settings.uri_path_normalization_mode = UriPathNormalizationMode::Disabled;
    match location {
        Location::Headers => settings.payload_checksum_kind = PayloadChecksumKind::XAmzSha256,
        Location::Query(expires) => {
            settings.payload_checksum_kind = PayloadChecksumKind::NoHeader;
            settings.signature_location = SignatureLocation::QueryParams;
            settings.expires_in = Some(expires);
        }
    }
    let parameters = v4::SigningParams::builder()
        .identity(&identity)
        .region(region)
        .name("s3")
        .time(time)
        .settings(settings)
        .build()
        .context(SigningParametersSnafu)?
        .into();
    let request =
        SignableRequest::new(method, url, headers.iter().copied(), body).context(SigningSnafu)?;
    let (instructions, _) = http_request::sign(request, &parameters)
        .context(SigningSnafu)?
        .into_parts();
    Ok(instructions)
}

impl S3Kv {
    /// Sign a multipart part's PUT, binding the part's SHA-256 `hash`.
    pub(crate) fn payload_signature(
        &self,
        url: &url::Url,
        hash: &str,
        credentials: &Credentials,
    ) -> Result<SigningInstructions, Error> {
        sign(
            credentials,
            self.bucket.region(),
            "PUT",
            url.as_str(),
            &[],
            SignableBody::Precomputed(hash.to_owned()),
            SystemTime::now(),
            Location::Headers,
        )
    }
}
