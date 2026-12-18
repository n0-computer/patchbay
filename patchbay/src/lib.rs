#![warn(missing_docs)]
#![warn(unreachable_pub)]
#![warn(unused_qualifications)]
#![deny(unsafe_op_in_unsafe_fn)]

//! Realistic network topologies from Linux network namespaces.
//!
//! patchbay gives you routers, devices, NAT, firewalls, and link conditions
//! backed by real kernel networking. Each node lives in its own network
//! namespace with veth pairs, nftables rules, and tc netem qdiscs, so the
//! code running inside sees exactly what it would see on a separate machine.
//! No root required: the library bootstraps into an unprivileged user
//! namespace before Tokio starts.
//!
//! # Building a topology
//!
//! A [`Lab`] owns a root namespace with an IX (Internet Exchange) bridge.
//! [`Lab::add_router`] and [`Lab::add_device`] return builders that configure
//! the node and wire it into the topology. Once built, [`Device`], [`Router`],
//! and [`Ix`] are lightweight cloneable handles for running code inside the
//! namespace.
//!
//! ```no_run
//! # use patchbay::*;
//! # #[tokio::main(flavor = "current_thread")]
//! # async fn main() -> anyhow::Result<()> {
//! let lab = Lab::new().await?;
//!
//! // A datacenter router: devices get globally routable IPs, no NAT.
//! let dc = lab
//!     .add_router("dc")
//!     .preset(RouterPreset::Public)
//!     .build()
//!     .await?;
//!
//! // A home router behind the IX with residential NAT and a firewall.
//! let home = lab
//!     .add_router("home")
//!     .preset(RouterPreset::Home)
//!     .build()
//!     .await?;
//!
//! // A laptop on the home network with a lossy WiFi link.
//! let laptop = lab
//!     .add_device("laptop")
//!     .iface("wlan0", home.id())
//!     .build()
//!     .await?;
//!
//! // A server in the datacenter with a clean link.
//! let server = lab
//!     .add_device("server")
//!     .iface("eth0", dc.id())
//!     .build()
//!     .await?;
//! # Ok(())
//! # }
//! ```
//!
//! # Running code in namespaces
//!
//! Every handle provides several ways to execute code inside its namespace.
//! Namespace transitions happen on dedicated worker threads, so callers never
//! call `setns` directly and can use any Tokio runtime flavor.
//!
//! ```no_run
//! # use patchbay::*;
//! # async fn example(dev: Device, server: Device) -> anyhow::Result<()> {
//! // Async task on the namespace's single-threaded tokio runtime.
//! let addr = server.ip().unwrap();
//! let jh = dev.spawn(async move |_dev| {
//!     let stream = tokio::net::TcpStream::connect((addr, 8080)).await?;
//!     anyhow::Ok(stream.local_addr()?)
//! })?;
//! let local_addr = jh.await??;
//!
//! // OS command (tokio::process::Command variant).
//! let mut child = dev.spawn_command({
//!     let mut cmd = tokio::process::Command::new("ping");
//!     cmd.args(["-c1", &server.ip().unwrap().to_string()]);
//!     cmd
//! })?;
//! child.wait().await?;
//!
//! // Blocking closure on the sync worker (fast, non-I/O work).
//! let lo_addr = dev.run_sync(|| {
//!     let sock = std::net::UdpSocket::bind("0.0.0.0:0")?;
//!     Ok(sock.local_addr()?)
//! })?;
//! # Ok(())
//! # }
//! ```
//!
//! # Router presets
//!
//! [`RouterPreset`] bundles NAT, firewall, IP support, and address-pool
//! settings to match real-world deployments in a single call. Individual
//! builder methods called after [`RouterBuilder::preset`] override preset
//! values.
//!
//! | Preset | NAT | Firewall | IP | Use case |
//! |--------|-----|----------|----|----------|
//! | [`Home`](RouterPreset::Home) | `Moderate` (EIM+APDF) | Block inbound | Dual | Consumer router (FritzBox, UniFi) |
//! | [`Public`](RouterPreset::Public) | None | None | Dual | Datacenter switch, ISP handoff |
//! | [`PublicV4`](RouterPreset::PublicV4) | None | None | V4 | Legacy v4-only hosting |
//! | [`IspCgnat`](RouterPreset::IspCgnat) | `Moderate` (EIM+APDF) | Block inbound | Dual | RFC 6888 compliant CGNAT |
//! | [`IspCgnatSymmetric`](RouterPreset::IspCgnatSymmetric) | `Strict` (EDM+APDF, random) | Block inbound | Dual | Symmetric CGNAT, including cellular |
//! | [`IspV6`](RouterPreset::IspV6) | NAT64 | Block inbound | V6 | T-Mobile, Jio-style IPv6-only |
//! | [`Corporate`](RouterPreset::Corporate) | `Strict` (EDM+APDF, random) | TCP 80/443, UDP 53 only | Dual | Enterprise firewall |
//! | [`Hotel`](RouterPreset::Hotel) | `Strict` (EDM+APDF, random) | Captive portal (no UDP) | V4 | Guest WiFi |
//! | [`Cloud`](RouterPreset::Cloud) | `Strict` (EDM+APDF, random) | None | Dual | AWS/GCP/Azure NAT gateway |
//!
//! # Link conditions
//!
//! [`LinkCondition`] presets model common last-mile networks via `tc netem`
//! and `tc tbf`. Apply them at build time through the device builder or
//! change them dynamically via the [`Iface`] handle.
//!
//! ```no_run
//! # use patchbay::*;
//! # async fn example(dev: Device) -> anyhow::Result<()> {
//! // Switch from WiFi to a degraded 3G link at runtime.
//! dev.iface("wlan0")
//!     .unwrap()
//!     .set_condition(LinkCondition::mobile_3g(), LinkDirection::Both)
//!     .await?;
//!
//! // Or use fully custom parameters.
//! dev.iface("wlan0")
//!     .unwrap()
//!     .set_condition(
//!         LinkCondition::new()
//!             .latency_ms(200)
//!             .loss_pct(5.0)
//!             .rate_kbit(500),
//!         LinkDirection::Both,
//!     )
//!     .await?;
//! # Ok(())
//! # }
//! ```
//!
//! # Multi-region routing
//!
//! Routers can be placed in regions with simulated inter-region latency.
//! Traffic between routers in different regions flows through dedicated
//! region-router namespaces with configurable impairment.
//!
//! ```no_run
//! # use patchbay::*;
//! # async fn example(lab: Lab) -> anyhow::Result<()> {
//! let eu = lab.add_region("eu").await?;
//! let us = lab.add_region("us").await?;
//! lab.link_regions(&eu, &us, RegionLink::good(80)).await?;
//!
//! let dc_eu = lab.add_router("dc-eu").region(&eu).build().await?;
//! let dc_us = lab.add_router("dc-us").region(&us).build().await?;
//! // Traffic between dc-eu and dc-us now carries ~80 ms of added latency.
//!
//! // Fault injection: break and restore the link at runtime.
//! lab.break_region_link(&eu, &us).await?;
//! lab.restore_region_link(&eu, &us).await?;
//! # Ok(())
//! # }
//! ```
//!
//! # Dynamic operations
//!
//! The topology is not static after setup. Devices can switch uplinks, change
//! default routes, toggle links, and routers can swap NAT modes, all at
//! runtime:
//!
//! ```no_run
//! # use patchbay::*;
//! # async fn example(dev: Device, router: Router, other: Router) -> anyhow::Result<()> {
//! dev.iface("wlan0").unwrap().replug(other.id()).await?;
//! dev.set_default_route("eth0").await?;
//! dev.iface("wlan0").unwrap().link_down().await?;
//! dev.iface("wlan0").unwrap().link_up().await?;
//! router.set_nat(Nat::Strict).await?;
//! router.flush_nat_state().await?;
//! # Ok(())
//! # }
//! ```
//!
//! # TOML configuration
//!
//! Labs can also be loaded from TOML files with [`Lab::load`]. See the
//! [TOML reference](https://n0-computer.github.io/patchbay/reference/toml-reference.html)
//! for the full syntax.
//!
//! # Containers
//!
//! With the `containers` cargo feature, off by default, a lab can run OCI
//! images with podman as devices. See `Lab::add_container` and the
//! [containers guide](https://n0-computer.github.io/patchbay/guide/containers.html).
//!
//! # Requirements
//!
//! Linux with unprivileged user namespaces enabled, plus `nft` and `tc` in
//! PATH. No root needed. Call [`init_userns`] before spawning any threads
//! to enter the user namespace. The process keeps its uid. Commands can run
//! as root on request with [`Device::as_root`] if the host has a subordinate id
//! range for the user.

use anyhow::{anyhow, bail, Context, Result};

/// TOML configuration structures used by [`Lab::load`].
pub mod config;
/// Shared filename constants for the run output directory.
pub mod consts;
#[cfg(feature = "containers")]
pub(crate) mod container;
#[cfg(not(feature = "containers"))]
#[path = "no_containers.rs"]
pub(crate) mod container;
pub(crate) mod core;
/// Device handle and builder.
pub(crate) mod device;
/// Minimal in-process DNS server for the lab IX bridge.
#[cfg(feature = "dns-server")]
pub mod dns_server;
/// Lab event system: typed events, state reducer, file writer.
pub mod event;
pub(crate) mod firewall;
/// Unified interface configuration and runtime handle.
pub(crate) mod iface;
mod lab;
mod metrics;
pub(crate) mod nat;
pub(crate) mod nat64;
mod netlink;
mod netns;
/// nftables rule generation, NAT application, and tc impairment.
pub(crate) mod nft;
#[path = "tracing.rs"]
mod ns_tracing;
mod qdisc;
/// Router handle, builder, and presets.
pub(crate) mod router;
#[allow(dead_code)]
pub(crate) mod test_utils;
#[cfg(test)]
mod tests;
mod userns;
/// String sanitizers for filenames and environment variable names.
pub mod util;
/// Async namespace setup: router, device, and root-ns wiring.
pub(crate) mod wiring;
pub(crate) mod writer;

#[cfg(feature = "containers")]
pub use container::{
    containers_supported, skip_container_test, Container, ContainerBuilder, ContainerChild,
    ContainerChildSync, ContainerCommand, PullPolicy,
};
pub use device::{Device, DeviceBuilder};
pub use firewall::PortPolicy;
pub use iface::{Iface, IfaceConfig};
pub use ipnet::Ipv4Net;
pub use lab::{
    ConntrackTimeouts, DefaultRegions, DelayDist, Firewall, FirewallConfig, FirewallConfigBuilder,
    IpSupport, Ipv6DadMode, Ipv6Profile, Ipv6ProvisioningMode, Ix, Lab, LabBuilder, LinkCondition,
    LinkDirection, Nat, NatConfig, NatConfigBuilder, NatConfigError, NatFiltering, NatMapping,
    NatV6Mode, OutDir, QdiscStats, Region, RegionLink, Slots, TestGuard,
};
pub use metrics::MetricsBuilder;
pub use router::{Router, RouterBuilder, RouterIface, RouterPreset};

#[cfg(feature = "dns-server")]
pub use crate::dns_server::DnsServer;
#[allow(deprecated)]
pub use crate::userns::init_userns_for_ctor;
pub use crate::{
    core::{NodeId, ReflectorGuard},
    event::{IfaceCounters, IfaceSnapshot, LabEvent, LabEventKind, LabState},
    userns::{init_userns, AsRoot},
};

/// Verifies the process has enough privileges to manage namespaces, routes, and raw sockets.
///
/// Checks for `CAP_NET_ADMIN`, `CAP_NET_RAW`, and `CAP_SYS_ADMIN` in the
/// effective capability set. Returns `Ok(())` if the process is root or all
/// capabilities are present.
///
/// # Errors
///
/// Returns an error listing the missing capabilities.
pub fn check_caps() -> Result<()> {
    if rustix::process::geteuid().is_root() {
        return Ok(());
    }
    let status = std::fs::read_to_string("/proc/self/status").context("read /proc/self/status")?;
    let cap_eff = status
        .lines()
        .find_map(|line| line.strip_prefix("CapEff:\t"))
        .ok_or_else(|| anyhow!("missing CapEff in /proc/self/status"))?;
    let cap_eff = u64::from_str_radix(cap_eff.trim(), 16).context("parse CapEff")?;
    const CAP_NET_ADMIN: u64 = 12;
    const CAP_NET_RAW: u64 = 13;
    const CAP_SYS_ADMIN: u64 = 21;
    let need = [
        ("CAP_NET_ADMIN", CAP_NET_ADMIN),
        ("CAP_NET_RAW", CAP_NET_RAW),
        ("CAP_SYS_ADMIN", CAP_SYS_ADMIN),
    ];
    let missing: Vec<&str> = need
        .into_iter()
        .filter(|(_, bit)| (cap_eff & (1u64 << bit)) == 0)
        .map(|(name, _)| name)
        .collect();
    if missing.is_empty() {
        Ok(())
    } else {
        bail!("missing capabilities: {}", missing.join(", "))
    }
}
