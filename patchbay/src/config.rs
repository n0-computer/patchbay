//! TOML configuration structures used by [`crate::Lab::load`].

use std::collections::HashMap;

use serde::Deserialize;

use crate::{IpSupport, Nat, NatV6Mode};

/// Parsed lab configuration from TOML.
#[derive(Deserialize, Clone, Default)]
#[non_exhaustive]
pub struct LabConfig {
    /// Optional region-latency map.
    pub region: Option<HashMap<String, RegionConfig>>,
    /// Router entries.
    #[serde(default)]
    pub router: Vec<RouterConfig>,
    /// Raw device tables; post-processed by [`LabBuilder::config`](crate::LabBuilder::config).
    #[serde(default)]
    pub device: HashMap<String, toml::Value>,
    /// Seeds the lab as [`LabBuilder::seed`](crate::LabBuilder::seed) does.
    #[serde(default, deserialize_with = "coerce::opt_num_or_string")]
    pub seed: Option<u64>,
}

/// Per-region latency configuration.
#[derive(Deserialize, Clone, Default)]
#[non_exhaustive]
pub struct RegionConfig {
    /// Map of target-region name to one-way latency in ms.
    #[serde(default)]
    pub latencies: HashMap<String, u32>,
}

/// Router configuration entry.
#[derive(Deserialize, Clone)]
#[non_exhaustive]
pub struct RouterConfig {
    /// Router name.
    pub name: String,
    /// Optional region tag (used for inter-region latency rules).
    pub region: Option<String>,
    /// Name of the upstream router.  If absent the router attaches to the IX switch.
    pub upstream: Option<String>,
    /// NAT mode.  Defaults to `"none"` (public downstream, no NAT).
    #[serde(default)]
    pub nat: Nat,
    /// IP address family support.  Defaults to `"v4-only"`.
    #[serde(default)]
    pub ip_support: IpSupport,
    /// IPv6 NAT mode.  Defaults to `"none"`.
    #[serde(default)]
    pub nat_v6: NatV6Mode,
    /// Optional override for RA emission in RA-driven provisioning mode.
    pub ra_enabled: Option<bool>,
    /// Optional RA interval in seconds.
    pub ra_interval_secs: Option<u64>,
    /// Optional RA lifetime in seconds.
    pub ra_lifetime_secs: Option<u64>,
}

impl RouterConfig {
    /// Creates a router entry named `name` with the defaults of the TOML format.
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            region: None,
            upstream: None,
            nat: Nat::default(),
            ip_support: IpSupport::default(),
            nat_v6: NatV6Mode::default(),
            ra_enabled: None,
            ra_interval_secs: None,
            ra_lifetime_secs: None,
        }
    }
}

/// Serde helpers that accept a number or a bool, or its string form.
///
/// Matrix substitution in a sim produces strings, so a placeholder such as
/// `"${matrix.port}"` must work for a numeric field.
pub(crate) mod coerce {
    use std::{any::type_name, fmt, marker::PhantomData, str::FromStr};

    use serde::{
        de::{Error, Visitor},
        Deserializer,
    };

    /// Accepts a number, a bool or its string form, and the empty string as the default.
    pub(crate) fn num_or_string<'de, D, T>(de: D) -> Result<T, D::Error>
    where
        D: Deserializer<'de>,
        T: FromStr + Default,
        T::Err: fmt::Display,
    {
        Ok(opt_num_or_string(de)?.unwrap_or_default())
    }

    /// Like [`num_or_string`], but optional, with the empty string as `None`.
    pub(crate) fn opt_num_or_string<'de, D, T>(de: D) -> Result<Option<T>, D::Error>
    where
        D: Deserializer<'de>,
        T: FromStr,
        T::Err: fmt::Display,
    {
        de.deserialize_any(NumOrString(PhantomData))
    }

    /// Parses numbers through their string form, so errors name the type.
    struct NumOrString<T>(PhantomData<T>);

    impl<T: FromStr> NumOrString<T>
    where
        T::Err: fmt::Display,
    {
        fn parse<E: Error>(value: &str) -> Result<Option<T>, E> {
            let parsed = value.parse().map(Some);
            parsed
                .map_err(|err| E::custom(format!("invalid {} `{value}`: {err}", type_name::<T>())))
        }
    }

    impl<'de, T: FromStr> Visitor<'de> for NumOrString<T>
    where
        T::Err: fmt::Display,
    {
        type Value = Option<T>;

        fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
            write!(f, "a {} or a string with one", type_name::<T>())
        }

        fn visit_bool<E: Error>(self, value: bool) -> Result<Self::Value, E> {
            Self::parse(&value.to_string())
        }

        fn visit_i64<E: Error>(self, value: i64) -> Result<Self::Value, E> {
            Self::parse(&value.to_string())
        }

        fn visit_u64<E: Error>(self, value: u64) -> Result<Self::Value, E> {
            Self::parse(&value.to_string())
        }

        fn visit_f64<E: Error>(self, value: f64) -> Result<Self::Value, E> {
            // `{:?}` keeps the `.0` of a whole float, which integer types reject.
            Self::parse(&format!("{value:?}"))
        }

        fn visit_str<E: Error>(self, value: &str) -> Result<Self::Value, E> {
            match value.trim() {
                "" => Ok(None),
                value => Self::parse(value),
            }
        }

        fn visit_none<E: Error>(self) -> Result<Self::Value, E> {
            Ok(None)
        }

        fn visit_unit<E: Error>(self) -> Result<Self::Value, E> {
            Ok(None)
        }

        fn visit_some<D: Deserializer<'de>>(self, de: D) -> Result<Self::Value, D::Error> {
            de.deserialize_any(self)
        }
    }
}
