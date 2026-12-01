//! Rules and settings shared by the host and its clients.

pub mod agent_platform;
pub mod workspace;

use std::borrow::Borrow;

#[derive(Debug, thiserror::Error)]
#[error("invalid identifier")]
pub struct InvalidId;

pub fn validate_id(value: &str) -> Result<(), InvalidId> {
    if (1..=128).contains(&value.len())
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
    {
        Ok(())
    } else {
        Err(InvalidId)
    }
}

macro_rules! identifier {
    ($name:ident) => {
        #[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
        pub struct $name(String);

        impl $name {
            pub fn as_str(&self) -> &str {
                &self.0
            }
        }

        impl TryFrom<String> for $name {
            type Error = InvalidId;

            fn try_from(value: String) -> Result<Self, Self::Error> {
                validate_id(&value)?;
                Ok(Self(value))
            }
        }

        impl Borrow<str> for $name {
            fn borrow(&self) -> &str {
                self.as_str()
            }
        }
    };
}

identifier!(ClientId);
identifier!(CompanionId);

pub fn safe_http_url(url: &url::Url) -> bool {
    fn allowed_v4(ip: std::net::Ipv4Addr) -> bool {
        !(ip.is_link_local() || ip.is_unspecified() || ip.is_multicast() || ip.is_broadcast())
    }

    matches!(url.scheme(), "https" | "http")
        && url.username().is_empty()
        && url.password().is_none()
        && match url.host() {
            Some(url::Host::Domain(name)) => {
                let name = name.trim_end_matches('.');
                !matches!(name, "" | "metadata.google.internal" | "metadata.azure.com")
                    && !name.ends_with(".metadata.google.internal")
            }
            Some(url::Host::Ipv4(ip)) => allowed_v4(ip),
            Some(url::Host::Ipv6(ip)) => {
                !ip.is_unicast_link_local()
                    && !ip.is_unspecified()
                    && !ip.is_multicast()
                    && ip.to_ipv4_mapped().is_none_or(allowed_v4)
            }
            None => false,
        }
}
