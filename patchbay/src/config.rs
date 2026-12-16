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
    #[serde(default, deserialize_with = "crate::qdisc::coerce::opt_or_string")]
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
