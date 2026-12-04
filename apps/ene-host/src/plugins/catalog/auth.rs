//! Validate declared credential destinations and headers before a package receives a grant.
use crate::{
    error::invalid, model::check_endpoint, plugins::runtime::service::http::is_host_owned,
};
use anyhow::Result;
use ene_plugin::{
    MAX_HTTP_HEADER_BYTES, MAX_HTTP_HEADER_FIELDS, ProviderConfiguration, provider::AuthProfile,
};
use http::{HeaderName, HeaderValue};
use std::collections::{BTreeMap, HashSet};

pub(crate) fn validate_auth(provider: &ProviderConfiguration) -> Result<()> {
    let credential_header = match &provider.auth {
        AuthProfile::Header { name } => {
            let name = header(name)?;
            if name != http::header::AUTHORIZATION && protected(&name) {
                return Err(invalid("invalid credential header"));
            }
            Some(name)
        }
        AuthProfile::TokenExchange {
            token_endpoint,
            credential_field,
            parameters,
            access_token_pointer,
        } => {
            validate_exchange(
                token_endpoint,
                credential_field,
                parameters,
                access_token_pointer.as_deref(),
            )?;
            Some(http::header::AUTHORIZATION)
        }
        AuthProfile::Query { .. } => return Err(invalid("query credentials are unsupported")),
        AuthProfile::Bearer => Some(http::header::AUTHORIZATION),
        AuthProfile::None => None,
    };
    if provider.headers.len() > MAX_HTTP_HEADER_FIELDS
        || provider
            .headers
            .iter()
            .map(|(name, value)| name.len() + value.len())
            .sum::<usize>()
            > MAX_HTTP_HEADER_BYTES
    {
        return Err(invalid("provider headers exceed the broker limit"));
    }
    let mut seen = HashSet::new();
    for (name, value) in &provider.headers {
        let name = header(name)?;
        if protected(&name) || Some(&name) == credential_header.as_ref() || !seen.insert(name) {
            return Err(invalid("invalid or conflicting provider header"));
        }
        HeaderValue::from_str(value).map_err(|_| invalid("invalid provider header value"))?;
    }
    Ok(())
}

fn header(name: &str) -> Result<HeaderName> {
    if name.len() > 128 {
        return Err(invalid("provider header name is too long"));
    }
    HeaderName::from_bytes(name.as_bytes()).map_err(|_| invalid("invalid provider header name"))
}

fn protected(name: &HeaderName) -> bool {
    is_host_owned(name)
        || matches!(
            name.as_str(),
            "connection"
                | "proxy-connection"
                | "transfer-encoding"
                | "keep-alive"
                | "upgrade"
                | "te"
                | "trailer"
        )
}

fn form_field(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 128
        && name == name.trim()
        && !name.chars().any(char::is_control)
}

/// The JSON pointer that selects the access token from a token response.
pub(crate) fn access_token_pointer(pointer: Option<&str>) -> &str {
    pointer.unwrap_or("/access_token")
}

fn validate_exchange(
    endpoint: &str,
    field: &str,
    parameters: &BTreeMap<String, String>,
    pointer: Option<&str>,
) -> Result<()> {
    if endpoint.len() > 4096
        || !form_field(field)
        || parameters.contains_key(field)
        || parameters.len() > 32
        || parameters.iter().any(|(name, value)| {
            !form_field(name) || value.len() > 4096 || value.chars().any(char::is_control)
        })
        || parameters
            .iter()
            .map(|(name, value)| name.len() + value.len())
            .sum::<usize>()
            > 16 * 1024
    {
        return Err(invalid("invalid token exchange configuration"));
    }
    let pointer = access_token_pointer(pointer);
    let mut bytes = pointer.bytes();
    if !pointer.starts_with('/') || pointer.len() > 512 || pointer.chars().any(char::is_control) {
        return Err(invalid("invalid access token selector"));
    }
    while let Some(byte) = bytes.next() {
        if byte == b'~' && !matches!(bytes.next(), Some(b'0' | b'1')) {
            return Err(invalid("invalid access token selector"));
        }
    }
    check_endpoint(endpoint)?;
    Ok(())
}
