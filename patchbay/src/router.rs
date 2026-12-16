//! Router handle and builder.

use std::{
    net::{Ipv4Addr, Ipv6Addr, SocketAddr},
    path::PathBuf,
    process::Command,
    sync::Arc,
    thread,
};

use anyhow::{anyhow, bail, Context, Result};
use ipnet::{Ipv4Net, Ipv6Net};
use tracing::{debug, Instrument as _};

use crate::{
    core::{
        self, DownstreamPool, NodeId, RA_DEFAULT_ENABLED, RA_DEFAULT_INTERVAL_SECS,
        RA_DEFAULT_LIFETIME_SECS,
    },
    device::record_metric,
    event::{LabEventKind, RouterState},
    firewall::{Firewall, FirewallConfigBuilder},
    lab::{Ipv6ProvisioningMode, LabInner, LinkCondition, LinkDirection, QdiscStats},
    nat::{ConntrackTimeouts, IpSupport, Nat, NatConfig, NatV6Mode},
    netlink::Netlink,
    nft::{
        apply_firewall, apply_nat_for_router, apply_nat_v6, apply_or_remove_impair, qdisc_stats_in,
        remove_firewall, run_nft_in,
    },
    wiring::{self, setup_router_async, RouterSetupData},
};

async fn reconcile_radriven_default_v6_routes(
    lab: &Arc<LabInner>,
    router: NodeId,
    install_ll: Option<Ipv6Addr>,
) -> Result<()> {
    let targets = {
        let inner = lab.core.lock().unwrap();
        inner.router_default_v6_targets(router, lab.ipv6_provisioning_mode)?
    };
    for t in targets {
        let ifname = t.ifname.to_string();
        wiring::nl_run(&lab.netns, &t.ns, move |nl: Netlink| async move {
            nl.set_default_route_v6(&ifname, install_ll).await
        })
        .await?;
    }
    Ok(())
}

// ─────────────────────────────────────────────
// RouterIface
// ─────────────────────────────────────────────

/// Owned snapshot of a single router network interface.
#[derive(Clone, Debug)]
pub struct RouterIface {
    ifname: String,
    ip: Option<Ipv4Addr>,
    ip_v6: Option<Ipv6Addr>,
    ll_v6: Option<Ipv6Addr>,
}

impl RouterIface {
    /// Returns the interface name.
    pub fn name(&self) -> &str {
        &self.ifname
    }

    /// Returns the assigned IPv4 address, if any.
    pub fn ip(&self) -> Option<Ipv4Addr> {
        self.ip
    }

    /// Returns the assigned IPv6 address, if any.
    pub fn ip6(&self) -> Option<Ipv6Addr> {
        self.ip_v6
    }

    /// Returns the assigned IPv6 link-local address, if any.
    pub fn ll6(&self) -> Option<Ipv6Addr> {
        self.ll_v6
    }
}

// ─────────────────────────────────────────────
// Router handle
// ─────────────────────────────────────────────

/// Cloneable handle to a router in the lab topology.
///
/// Same pattern as [`Device`](crate::Device): holds [`NodeId`] + `Arc<LabInner>`.
///
/// [`name`](Self::name) and [`ns`](Self::ns) are cached and always available.
/// Other accessors return `None` if the router has been removed via
/// [`Lab::remove_router`](crate::Lab::remove_router). Mutation methods return
/// `Err` in that case.
pub struct Router {
    id: NodeId,
    name: Arc<str>,
    ns: Arc<str>,
    lab: Arc<LabInner>,
    dispatch: tracing::Dispatch,
}

impl Clone for Router {
    fn clone(&self) -> Self {
        Self {
            id: self.id,
            name: Arc::clone(&self.name),
            ns: Arc::clone(&self.ns),
            lab: Arc::clone(&self.lab),
            dispatch: self.dispatch.clone(),
        }
    }
}

impl std::fmt::Debug for Router {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Router")
            .field("id", &self.id)
            .field("name", &self.name)
            .finish()
    }
}

impl Router {
    pub(crate) fn new(id: NodeId, name: Arc<str>, ns: Arc<str>, lab: Arc<LabInner>) -> Self {
        let dispatch = lab
            .netns
            .dispatch_for(&ns)
            .unwrap_or_else(|| tracing::dispatcher::get_default(|d| d.clone()));
        Self {
            id,
            name,
            ns,
            lab,
            dispatch,
        }
    }

    /// Enter this router's tracing context.
    pub fn enter_tracing(&self) -> tracing::subscriber::DefaultGuard {
        tracing::dispatcher::set_default(&self.dispatch)
    }

    /// Record a single metric.
    pub fn record(&self, key: &str, value: f64) {
        record_metric(&self.dispatch, key, value);
    }

    /// Returns a builder for recording multiple metrics at once.
    pub fn metrics(&self) -> crate::metrics::MetricsBuilder {
        crate::metrics::MetricsBuilder::new(self.dispatch.clone())
    }

    /// Record all counter/gauge values from an iroh-metrics group.
    ///
    /// Iterates the group's metrics and emits each counter or gauge as a
    /// patchbay metric line. Histograms are skipped.
    #[cfg(feature = "iroh-metrics")]
    pub fn record_iroh_metrics(&self, group: &dyn iroh_metrics::MetricsGroup) {
        let _guard = self.enter_tracing();
        let mut builder = self.metrics();
        for item in group.iter() {
            let value: f64 = match item.value() {
                iroh_metrics::MetricValue::Counter(v) => v as f64,
                iroh_metrics::MetricValue::Gauge(v) => v as f64,
                _ => continue,
            };
            builder = builder.record(item.name(), value);
        }
        builder.emit();
    }

    /// Returns the node identifier.
    pub fn id(&self) -> NodeId {
        self.id
    }

    /// Returns the router name.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Returns the network namespace name for this router.
    pub fn ns(&self) -> &str {
        &self.ns
    }

    /// Builds a path in the lab run directory for this router.
    ///
    /// Returns `None` when the lab was created without an output directory.
    /// The resulting filename is `router.{name}.{suffix}`.
    pub fn filepath(&self, suffix: &str) -> Option<PathBuf> {
        let run_dir = self.lab.run_dir.as_ref()?;
        let suffix = suffix.trim_start_matches('.');
        let filename = crate::consts::node_file(crate::consts::KIND_ROUTER, &self.name, suffix);
        Some(run_dir.join(filename))
    }

    /// Returns a snapshot of the named router interface, if it exists.
    pub fn iface(&self, name: &str) -> Option<RouterIface> {
        self.interfaces()
            .into_iter()
            .find(|iface| iface.name() == name)
    }

    /// Returns snapshots of all router-facing interfaces.
    ///
    /// Currently includes WAN (`ix` or `wan`) and downstream bridge interface.
    pub fn interfaces(&self) -> Vec<RouterIface> {
        let core = self.lab.core.lock().unwrap();
        let Some(router) = core.router(self.id) else {
            return vec![];
        };
        let mut out = Vec::new();
        let wan_if = router.wan_ifname(core.ix_sw());
        out.push(RouterIface {
            ifname: wan_if.to_string(),
            ip: router.upstream_ip,
            ip_v6: router.upstream_ip_v6,
            ll_v6: router.upstream_ll_v6,
        });
        out.push(RouterIface {
            ifname: router.downlink_bridge.to_string(),
            ip: router.downstream_gw,
            ip_v6: router.downstream_gw_v6,
            ll_v6: router.downstream_ll_v6,
        });
        out
    }

    /// Returns the region label, if set.
    ///
    /// Returns `None` if the router has been removed or no region is assigned.
    pub fn region(&self) -> Option<String> {
        self.lab
            .with_router(self.id, |r| r.region.as_ref().map(|s| s.to_string()))
            .flatten()
    }

    /// Returns the effective NAT configuration for this router.
    ///
    /// Returns `None` when NAT is disabled, when the router has been
    /// removed, or when no config is set. Matches the pattern used by
    /// other router accessors ([`mtu`](Self::mtu),
    /// [`uplink_ip`](Self::uplink_ip), etc.).
    pub fn nat_config(&self) -> Option<NatConfig> {
        self.lab.with_router(self.id, |r| r.cfg.nat).flatten()
    }

    /// Returns the configured MTU, if set.
    ///
    /// Returns `None` if the router has been removed or no MTU is configured.
    pub fn mtu(&self) -> Option<u32> {
        self.lab.with_router(self.id, |r| r.cfg.mtu).flatten()
    }

    /// Returns the uplink (WAN-side) IP, if connected.
    ///
    /// Returns `None` if the router has been removed or no uplink IP is assigned.
    pub fn uplink_ip(&self) -> Option<Ipv4Addr> {
        self.lab.with_router(self.id, |r| r.upstream_ip).flatten()
    }

    /// Returns the downstream subnet CIDR, if allocated.
    ///
    /// Returns `None` if the router has been removed or no downstream is allocated.
    pub fn downstream_cidr(&self) -> Option<Ipv4Net> {
        self.lab
            .with_router(self.id, |r| r.downstream_cidr)
            .flatten()
    }

    /// Returns the downstream gateway address, if allocated.
    ///
    /// Returns `None` if the router has been removed or no downstream is allocated.
    pub fn downstream_gw(&self) -> Option<Ipv4Addr> {
        self.lab.with_router(self.id, |r| r.downstream_gw).flatten()
    }

    /// Returns which IP address families this router supports, or `None` if
    /// the router has been removed.
    pub fn ip_support(&self) -> Option<IpSupport> {
        self.lab.with_router(self.id, |r| r.cfg.ip_support)
    }

    /// Returns the uplink (WAN-side) IPv6 address, if connected.
    ///
    /// Returns `None` if the router has been removed or no IPv6 uplink is assigned.
    pub fn uplink_ip_v6(&self) -> Option<Ipv6Addr> {
        self.lab
            .with_router(self.id, |r| r.upstream_ip_v6)
            .flatten()
    }

    /// Returns the downstream IPv6 subnet CIDR, if allocated.
    ///
    /// Returns `None` if the router has been removed or no IPv6 downstream is allocated.
    pub fn downstream_cidr_v6(&self) -> Option<Ipv6Net> {
        self.lab
            .with_router(self.id, |r| r.downstream_cidr_v6)
            .flatten()
    }

    /// Returns the downstream IPv6 gateway address, if allocated.
    ///
    /// Returns `None` if the router has been removed or no IPv6 downstream is allocated.
    pub fn downstream_gw_v6(&self) -> Option<Ipv6Addr> {
        self.lab
            .with_router(self.id, |r| r.downstream_gw_v6)
            .flatten()
    }

    /// Returns the IPv6 NAT mode, or `None` if the router has been removed.
    pub fn nat_v6_mode(&self) -> Option<NatV6Mode> {
        self.lab.with_router(self.id, |r| r.cfg.nat_v6)
    }

    /// Returns whether RA emission is enabled for this router, if present.
    pub fn ra_enabled(&self) -> Option<bool> {
        self.lab.with_router(self.id, |r| r.cfg.ra_enabled)
    }

    /// Returns RA emission interval in seconds for this router, if present.
    pub fn ra_interval_secs(&self) -> Option<u64> {
        self.lab.with_router(self.id, |r| r.cfg.ra_interval_secs)
    }

    /// Returns RA lifetime in seconds for this router, if present.
    pub fn ra_lifetime_secs(&self) -> Option<u64> {
        self.lab.with_router(self.id, |r| r.cfg.ra_lifetime_secs)
    }

    // ── Dynamic operations ──────────────────────────────────────────────

    /// Updates the RA enabled flag at runtime.
    ///
    /// This affects subsequent RA-driven route refresh operations and any
    /// future device wiring. Existing RA worker task lifecycle is not changed.
    /// RA behavior in patchbay is currently modeled through structured events
    /// and route updates, not raw ICMPv6 control packets.
    pub async fn set_ra_enabled(&self, enabled: bool) -> Result<()> {
        let op = self
            .lab
            .with_router(self.id, |r| Arc::clone(&r.op))
            .ok_or_else(|| anyhow!("router removed"))?;
        let _guard = op.lock().await;
        let install_ll = {
            let mut inner = self.lab.core.lock().unwrap();
            let router = inner
                .router_mut(self.id)
                .ok_or_else(|| anyhow!("router removed"))?;
            router.cfg.ra_enabled = enabled;
            router.ra_runtime.set_enabled(enabled);
            let ll = router.downstream_ll_v6;
            if self.lab.ipv6_provisioning_mode == Ipv6ProvisioningMode::RaDriven
                && router.ra_default_enabled()
            {
                ll
            } else {
                None
            }
        };
        if self.lab.ipv6_provisioning_mode == Ipv6ProvisioningMode::RaDriven {
            reconcile_radriven_default_v6_routes(&self.lab, self.id, install_ll).await?;
        }
        Ok(())
    }

    /// Updates RA interval in seconds at runtime.
    ///
    /// Value is clamped to at least one second.
    /// Existing RA worker task lifecycle is not changed.
    /// This interval controls modeled RA event cadence.
    pub async fn set_ra_interval_secs(&self, secs: u64) -> Result<()> {
        let op = self
            .lab
            .with_router(self.id, |r| Arc::clone(&r.op))
            .ok_or_else(|| anyhow!("router removed"))?;
        let _guard = op.lock().await;
        let mut inner = self.lab.core.lock().unwrap();
        let router = inner
            .router_mut(self.id)
            .ok_or_else(|| anyhow!("router removed"))?;
        router.cfg.ra_interval_secs = secs.max(1);
        router.ra_runtime.set_interval_secs(secs);
        Ok(())
    }

    /// Updates RA lifetime in seconds at runtime.
    ///
    /// A value of `0` represents default-router withdrawal semantics.
    /// Existing RA worker task lifecycle is not changed.
    /// This affects modeled route withdrawal in RA-driven mode.
    pub async fn set_ra_lifetime_secs(&self, secs: u64) -> Result<()> {
        let op = self
            .lab
            .with_router(self.id, |r| Arc::clone(&r.op))
            .ok_or_else(|| anyhow!("router removed"))?;
        let _guard = op.lock().await;
        let install_ll = {
            let mut inner = self.lab.core.lock().unwrap();
            let router = inner
                .router_mut(self.id)
                .ok_or_else(|| anyhow!("router removed"))?;
            router.cfg.ra_lifetime_secs = secs;
            router.ra_runtime.set_lifetime_secs(secs);
            let ll = router.downstream_ll_v6;
            if self.lab.ipv6_provisioning_mode == Ipv6ProvisioningMode::RaDriven
                && router.ra_default_enabled()
            {
                ll
            } else {
                None
            }
        };
        if self.lab.ipv6_provisioning_mode == Ipv6ProvisioningMode::RaDriven {
            reconcile_radriven_default_v6_routes(&self.lab, self.id, install_ll).await?;
        }
        Ok(())
    }

    /// Replaces NAT rules on this router at runtime.
    ///
    /// Flushes the `ip nat` and `ip filter` nftables tables, then re-applies
    /// rules matching `mode`. The change takes effect immediately for new
    /// connections; existing conntrack entries are not flushed (use
    /// [`flush_nat_state`](Self::flush_nat_state) for that).
    ///
    /// # Errors
    ///
    /// Returns an error if the router has been removed or nftables commands fail.
    pub async fn set_nat<T: Into<Option<NatConfig>>>(&self, mode: T) -> Result<()> {
        let mode = mode.into();
        let op = self
            .lab
            .with_router(self.id, |r| Arc::clone(&r.op))
            .ok_or_else(|| anyhow!("router removed"))?;
        let _guard = op.lock().await;
        let (nat_params, cfg) = {
            let mut inner = self.lab.core.lock().unwrap();
            inner.set_router_nat_mode(self.id, mode)?;
            let cfg = inner.router_effective_cfg(self.id)?;
            let nat_params = inner.router_nat_params(self.id)?;
            (nat_params, cfg)
        };
        // Delete the whole tables rather than flushing: `flush` leaves named
        // sets (`@contacted` for ADF) in place across transitions, which
        // would bleed previous ADF state into the new config.
        run_nft_in(&self.lab.netns, &nat_params.ns, "delete table ip nat")
            .await
            .ok();
        run_nft_in(&self.lab.netns, &nat_params.ns, "delete table ip filter")
            .await
            .ok();
        apply_nat_for_router(
            &self.lab.netns,
            &nat_params.ns,
            &cfg,
            &nat_params.wan_if,
            nat_params.upstream_ip,
        )
        .await?;

        self.lab.emit(LabEventKind::NatChanged {
            router: self.name.to_string(),
            nat: mode,
        });
        Ok(())
    }

    /// Replaces IPv6 NAT rules on this router at runtime.
    ///
    /// Flushes the `ip6 nat` nftables table, then applies rules matching
    /// `mode` (NPTv6 prefix translation or stateful masquerade). Pass
    /// [`NatV6Mode::None`] to remove all IPv6 NAT rules.
    ///
    /// # Errors
    ///
    /// Returns an error if the router has been removed or nftables commands fail.
    pub async fn set_nat_v6_mode(&self, mode: NatV6Mode) -> Result<()> {
        let op = self
            .lab
            .with_router(self.id, |r| Arc::clone(&r.op))
            .ok_or_else(|| anyhow!("router removed"))?;
        let _guard = op.lock().await;
        let p = self
            .lab
            .core
            .lock()
            .unwrap()
            .router_nat_v6_params(self.id)?;
        run_nft_in(&self.lab.netns, &p.ns, "flush table ip6 nat")
            .await
            .ok();
        apply_nat_v6(
            &self.lab.netns,
            &p.ns,
            mode,
            &p.wan_if,
            p.lan_prefix,
            p.wan_prefix,
        )
        .await?;
        self.lab
            .core
            .lock()
            .unwrap()
            .set_router_nat_v6_mode(self.id, mode)?;

        self.lab.emit(LabEventKind::NatV6Changed {
            router: self.name.to_string(),
            nat_v6: mode,
        });
        Ok(())
    }

    /// Flushes the conntrack table, forcing all active NAT mappings to expire.
    ///
    /// Subsequent flows get new external port assignments. Pair with
    /// [`set_nat`](Self::set_nat) when testing mode transitions.
    ///
    /// # Errors
    ///
    /// Returns an error if the router has been removed or `conntrack -F` fails.
    pub async fn flush_nat_state(&self) -> Result<()> {
        let op = self
            .lab
            .with_router(self.id, |r| Arc::clone(&r.op))
            .ok_or_else(|| anyhow!("router removed"))?;
        let _guard = op.lock().await;
        let ns = self.ns.to_string();
        let rt = self.lab.netns.rt_handle_for(&ns)?;
        rt.spawn(async move {
            let st = tokio::process::Command::new("conntrack")
                .arg("-F")
                .status()
                .await
                .context("spawn conntrack -F")?;
            if !st.success() {
                bail!("conntrack -F failed: {st}");
            }
            Ok(())
        })
        .await
        .context("conntrack flush task panicked")??;

        self.lab.emit(LabEventKind::NatStateFlushed {
            router: self.name.to_string(),
        });
        Ok(())
    }

    // ── Spawn / run ────────────────────────────────────────────────────

    /// Spawns an async task on this router's namespace tokio runtime.
    ///
    /// The closure receives a cloned [`Router`] handle and can use
    /// `tokio::net` for network I/O through this router's namespace.
    ///
    /// # Errors
    ///
    /// Returns an error if the namespace worker is not available.
    pub fn spawn<F, Fut, T>(&self, f: F) -> Result<tokio::task::JoinHandle<T>>
    where
        F: FnOnce(Router) -> Fut + Send + 'static,
        Fut: std::future::Future<Output = T> + Send + 'static,
        T: Send + 'static,
    {
        let rt = self.lab.rt_handle_for(&self.ns)?;
        let handle = self.clone();
        Ok(rt.spawn(f(handle)))
    }

    /// Runs a short-lived sync closure in this router's network namespace.
    ///
    /// Blocks the caller until the closure returns. Only for fast,
    /// non-blocking work. **Never** perform TCP/UDP I/O here.
    pub fn run_sync<F, R>(&self, f: F) -> Result<R>
    where
        F: FnOnce() -> Result<R> + Send + 'static,
        R: Send + 'static,
    {
        self.lab.netns.run_closure_in(&self.ns, f)
    }

    /// Spawns a dedicated OS thread in this router's network namespace.
    ///
    /// The thread inherits the namespace's network stack and DNS overlays.
    pub fn spawn_thread<F, R>(&self, f: F) -> Result<thread::JoinHandle<Result<R>>>
    where
        F: FnOnce() -> Result<R> + Send + 'static,
        R: Send + 'static,
    {
        self.lab.netns.spawn_thread_in(&self.ns, f)
    }

    /// Returns a handle that spawns commands as root in this router's namespace.
    ///
    /// See [`AsRoot`](crate::AsRoot) for when root is available and what it
    /// means for files on the host.
    pub fn as_root(&self) -> crate::AsRoot<'_> {
        crate::AsRoot::new(&self.lab, self.ns.to_string())
    }

    /// Spawns a [`tokio::process::Command`] in this router's network namespace.
    ///
    /// The child is registered with the namespace's tokio reactor. It ends
    /// with the router, like one from [`Device::spawn_command`](crate::Device::spawn_command).
    pub fn spawn_command(&self, cmd: tokio::process::Command) -> Result<tokio::process::Child> {
        self.lab.netns.spawn_command(&self.ns, cmd)
    }

    /// Spawns a [`std::process::Command`] in this router's network namespace.
    ///
    /// The child inherits the namespace's DNS bind-mounts. It ends with the
    /// router, like one from [`Device::spawn_command`](crate::Device::spawn_command).
    pub fn spawn_command_sync(&self, cmd: Command) -> Result<std::process::Child> {
        self.lab.netns.spawn_command_sync(&self.ns, cmd)
    }

    /// Applies or removes impairment on this router's downlink bridge.
    ///
    /// Affects download-direction traffic to **all** downstream devices.
    /// Pass `Some(condition)` to apply `tc netem` rules on the bridge, or
    /// `None` to remove any existing impairment.
    ///
    /// # Errors
    ///
    /// Returns an error if the router has been removed or `tc` rejects the
    /// condition.
    pub async fn set_downlink_condition(&self, impair: Option<LinkCondition>) -> Result<()> {
        let op = self
            .lab
            .with_router(self.id, |r| Arc::clone(&r.op))
            .ok_or_else(|| anyhow!("router removed"))?;
        let _guard = op.lock().await;
        debug!(router = ?self.id, impair = ?impair, "router: set_downlink_condition");
        let bridge = self
            .lab
            .with_router(self.id, |r| r.downlink_bridge.clone())
            .ok_or_else(|| anyhow!("router removed"))?;
        let seeds = self
            .lab
            .core
            .lock()
            .expect("poisoned")
            .link_seeds(&self.name);
        // The bridge's name differs between labs, so the seed uses a fixed name.
        let seeded = impair.map(|c| seeds.seed_condition(c, "downlink", LinkDirection::Egress));
        apply_or_remove_impair(&self.lab.netns, &self.ns, &bridge, seeded).await?;
        self.lab.emit(LabEventKind::DownlinkConditionChanged {
            router: self.name.to_string(),
            condition: seeded,
        });
        Ok(())
    }

    /// Returns the counters of the qdiscs on this router's downlink bridge, the root first.
    ///
    /// # Errors
    ///
    /// Returns an error if the router has been removed.
    pub async fn downlink_qdisc_stats(&self) -> Result<Vec<QdiscStats>> {
        let bridge = self
            .lab
            .with_router(self.id, |r| r.downlink_bridge.clone())
            .ok_or_else(|| anyhow!("router removed"))?;
        qdisc_stats_in(&self.lab.netns, &self.ns, &bridge).await
    }

    /// Sets or removes the firewall on this router at runtime.
    ///
    /// Removes any existing firewall rules before applying the new preset.
    /// Pass [`Firewall::None`] to remove all firewall rules without adding new ones.
    ///
    /// # Errors
    ///
    /// Returns an error if the router has been removed or nftables commands fail.
    pub async fn set_firewall(&self, fw: Firewall) -> Result<()> {
        let op = self
            .lab
            .with_router(self.id, |r| Arc::clone(&r.op))
            .ok_or_else(|| anyhow!("router removed"))?;
        let _guard = op.lock().await;
        let wan_if: Arc<str> = {
            let mut inner = self.lab.core.lock().unwrap();
            inner.set_router_firewall(self.id, fw.clone())?;
            let ix_sw = inner.ix_sw();
            inner
                .router(self.id)
                .map(|r| Arc::<str>::from(r.wan_ifname(ix_sw)))
                .ok_or_else(|| anyhow!("router removed"))?
        };
        let ns = self.ns.to_string();
        // Always remove existing rules first, then apply new ones.
        remove_firewall(&self.lab.netns, &ns).await?;
        apply_firewall(&self.lab.netns, &ns, &fw, &wan_if).await?;
        self.lab.emit(LabEventKind::FirewallChanged {
            router: self.name.to_string(),
            firewall: fw,
        });
        Ok(())
    }

    /// Spawns a STUN-like UDP reflector in this router's network namespace.
    ///
    /// See [`Device::spawn_reflector`](crate::Device::spawn_reflector) for details.
    pub async fn spawn_reflector(&self, bind: SocketAddr) -> Result<core::ReflectorGuard> {
        self.lab.spawn_reflector_in(&self.ns, bind).await
    }
}

// ─────────────────────────────────────────────
// RouterPreset
// ─────────────────────────────────────────────

/// Pre-built router configurations that match common real-world deployments.
///
/// Each preset configures NAT mode, firewall policy, IP address family, and
/// downstream address pool as a single unit. Methods called after `.preset()`
/// on the [`RouterBuilder`] override the preset's defaults, so you can start
/// from a known configuration and adjust only what your test needs.
///
/// The ISP presets cover different shapes of carrier-grade NAT. `IspCgnat`
/// is the RFC 6888 compliant fixed-line case. `IspCgnatSymmetric` covers
/// symmetric CGNAT, including typical cellular carriers. `IspV6` is the
/// IPv6-only case with NAT64.
///
/// # Example
///
/// ```ignore
/// let home = lab.add_router("home")
///     .preset(RouterPreset::Home)
///     .build().await?;
///
/// // Override NAT while keeping the rest of the Home preset:
/// let home = lab.add_router("home")
///     .preset(RouterPreset::Home)
///     .nat(Nat::Open)
///     .build().await?;
/// ```
///
/// # Double NAT
///
/// Double NAT (a home router behind ISP CGNAT, or a phone hotspot) is not
/// a single preset; it is a topology composed from two routers. Chain them
/// with [`upstream`](RouterBuilder::upstream):
///
/// ```ignore
/// let isp = lab.add_router("isp").preset(RouterPreset::IspCgnat).build().await?;
/// let home = lab.add_router("home")
///     .preset(RouterPreset::Home)
///     .upstream(isp.id())
///     .build().await?;
/// ```
#[derive(Clone, Copy, Debug)]
#[non_exhaustive]
pub enum RouterPreset {
    /// Residential home router.
    ///
    /// Models the standard consumer setup: a FritzBox, UniFi, TP-Link, or
    /// similar device where every LAN host gets an RFC 1918 IPv4 address
    /// behind NAT and a ULA IPv6 address behind a stateful firewall. The
    /// NAT is endpoint-independent mapping with address-and-port-dependent
    /// filtering (EIM+APDF), which preserves the external port and allows
    /// UDP hole-punching. The firewall blocks unsolicited inbound
    /// connections on both address families (RFC 6092 CE router behavior).
    ///
    /// Dual-stack, private downstream pool.
    Home,

    /// Public-IP router with no NAT or firewall.
    ///
    /// Downstream devices receive globally routable addresses on both
    /// address families. Use this for datacenter switches, ISP handoff
    /// points, VPS hosts, and any topology where devices need direct
    /// reachability without translation or filtering.
    ///
    /// Dual-stack, public downstream pool.
    Public,

    /// IPv4-only variant of [`Public`](Self::Public).
    ///
    /// Same behavior — no NAT, no firewall, public downstream — but
    /// without IPv6. Models legacy ISPs and v4-only VPS providers.
    ///
    /// V4-only, public downstream pool.
    PublicV4,

    /// ISP with RFC 6888 compliant carrier-grade NAT.
    ///
    /// Models a provider that shares a pool of public IPv4 addresses across
    /// subscribers via CGNAT. RFC 6888 mandates endpoint-independent mapping
    /// (EIM). In practice most compliant deployments pair EIM with
    /// address-and-port-dependent filtering (APDF), matching
    /// [`Nat::Moderate`], rather than the more permissive EIF
    /// that the original "full cone CGNAT" description implied. Standard
    /// UDP hole-punching succeeds. IPv6 addresses are globally routable but
    /// the firewall blocks unsolicited inbound.
    ///
    /// Dual-stack, private downstream pool.
    IspCgnat,

    /// ISP with symmetric CGNAT.
    ///
    /// Models carrier-grade NAT that uses endpoint-dependent mapping.
    /// Covers both fixed-line symmetric CGN deployments (where operators
    /// disable EIM) and cellular carriers on LTE or 5G, which in
    /// published measurement studies overwhelmingly deploy symmetric
    /// NAT. Hole-punching requires a relay. IPv6 inbound is blocked by
    /// a stateful firewall.
    ///
    /// The UDP stream timeout defaults to 180 seconds, which is close
    /// to common vendor defaults (Cisco ASR CGNAT, A10 Thunder CGN,
    /// Fortinet FortiGate CGNAT). Real deployments often run lower:
    /// Richter et al. (IMC 2016) report a median mapping timeout of
    /// 65 seconds on cellular networks and 35 seconds on non-cellular
    /// CGN. When testing keep-alive behavior for a specific carrier,
    /// override with `.udp_stream_timeout(secs)`.
    ///
    /// patchbay simulates this as [`Nat::Strict`] with
    /// random port allocation. Real port-preserving symmetric CGNAT
    /// (SYMPP, punchable through port prediction) is not modeled
    /// distinctly; see [the NAT limits
    /// reference](https://github.com/n0-computer/patchbay/blob/main/docs/reference/nat-limitations.md).
    ///
    /// Dual-stack, private downstream pool.
    IspCgnatSymmetric,

    /// IPv6-only ISP or mobile carrier with NAT64.
    ///
    /// Models T-Mobile US, Jio, NTT Docomo, and other providers that run
    /// pure IPv6 networks. The device has no IPv4 address. A userspace
    /// SIIT translator on the router converts between IPv6 and IPv4 via
    /// the well-known prefix `64:ff9b::/96`, and nftables masquerade
    /// handles port mapping on the IPv4 side. A `BlockInbound` firewall
    /// prevents unsolicited connections.
    ///
    /// V6-only, public downstream pool.
    IspV6,

    /// Enterprise gateway with restrictive outbound filtering.
    ///
    /// Models a Cisco ASA, Palo Alto, or Fortinet appliance. Symmetric NAT
    /// (endpoint-dependent mapping) makes STUN useless — the external port
    /// changes with every new destination, so the reflexive address learned
    /// from a STUN server does not work for other peers. The `Corporate`
    /// firewall restricts outbound traffic to TCP 80/443 and UDP 53,
    /// blocking all other UDP. Applications behind this preset must fall
    /// back to TURN-over-TLS on port 443.
    ///
    /// Dual-stack, private downstream pool.
    Corporate,

    /// Hotel, airport, or conference guest WiFi.
    ///
    /// Symmetric NAT with a `CaptivePortal` firewall that allows TCP on
    /// any port but blocks all non-DNS UDP. This kills QUIC and prevents
    /// direct P2P, but TURN-over-TCP on non-standard ports can still work
    /// — unlike the stricter `Corporate` preset. IPv4-only, because most
    /// guest networks still do not offer IPv6.
    ///
    /// V4-only, private downstream pool.
    Hotel,

    /// Cloud NAT gateway.
    ///
    /// Models AWS NAT Gateway, Azure NAT Gateway, and GCP Cloud NAT. VPC
    /// instances get private addresses, and the NAT gateway handles
    /// public-facing translation with symmetric mapping. Timeouts are
    /// longer than residential NAT (350 seconds for UDP) to accommodate
    /// long-lived cloud workloads. No firewall — security groups and
    /// NACLs are a separate concern in cloud environments.
    ///
    /// Dual-stack, private downstream pool.
    Cloud,
}

impl RouterPreset {
    #[cfg(test)]
    pub(crate) fn nat_config(self) -> Option<NatConfig> {
        self.nat()
    }

    #[cfg(test)]
    pub(crate) fn firewall_for_tests(self) -> Firewall {
        self.firewall()
    }

    #[cfg(test)]
    pub(crate) fn nat_v6_for_tests(self) -> NatV6Mode {
        self.nat_v6()
    }

    #[cfg(test)]
    pub(crate) fn ip_support_for_tests(self) -> IpSupport {
        self.ip_support()
    }

    fn nat(self) -> Option<NatConfig> {
        // Each preset starts from a `Nat::*` expansion and overrides only
        // timeouts. `Nat::*.to_config()` supplies the mapping and filtering.
        //
        // `Nat::Strict` covers every symmetric-NAT preset. See
        // docs/reference/nat-limitations.md for why `IspCgnatSymmetric`
        // does not simulate port-preserving symmetric NAT (SYMPP)
        // distinctly from random-port symmetric NAT.
        let base = match self {
            Self::Public | Self::PublicV4 | Self::IspV6 => Nat::None,
            // RFC 6888 mandates EIM; most compliant deployments pair it
            // with APDF rather than EIF, matching Nat::Moderate.
            Self::Home | Self::IspCgnat => Nat::Moderate,
            Self::IspCgnatSymmetric | Self::Corporate | Self::Hotel | Self::Cloud => Nat::Strict,
        };
        let mut cfg = base.to_config()?;
        // Override only the timeouts that differ from the home-router default
        // (udp 30, udp_stream 300, tcp_established 7200).
        cfg.timeouts = match self {
            Self::Home | Self::IspCgnat => ConntrackTimeouts::default(),
            Self::IspCgnatSymmetric => ConntrackTimeouts {
                udp_stream: 180,
                tcp_established: 3600,
                ..Default::default()
            },
            Self::Corporate | Self::Hotel => ConntrackTimeouts {
                udp_stream: 120,
                tcp_established: 3600,
                ..Default::default()
            },
            Self::Cloud => ConntrackTimeouts {
                udp_stream: 350,
                tcp_established: 3600,
                ..Default::default()
            },
            Self::Public | Self::PublicV4 | Self::IspV6 => {
                unreachable!("presets without NAT returned via Nat::None above")
            }
        };
        Some(cfg)
    }

    fn nat_v6(self) -> NatV6Mode {
        match self {
            Self::IspV6 => NatV6Mode::Nat64,
            _ => NatV6Mode::None,
        }
    }

    fn firewall(self) -> Firewall {
        // S5: fixed-line CGNAT deployments block unsolicited inbound on v6
        // (Swisscom, Deutsche Telekom, Starlink), matching cellular. Only
        // the explicitly-public presets get Firewall::None.
        match self {
            Self::Home | Self::IspV6 | Self::IspCgnat | Self::IspCgnatSymmetric => {
                Firewall::BlockInbound
            }
            Self::Public | Self::PublicV4 | Self::Cloud => Firewall::None,
            Self::Corporate => Firewall::Corporate,
            Self::Hotel => Firewall::CaptivePortal,
        }
    }

    fn ip_support(self) -> IpSupport {
        match self {
            Self::PublicV4 | Self::Hotel => IpSupport::V4Only,
            Self::IspV6 => IpSupport::V6Only,
            _ => IpSupport::DualStack,
        }
    }

    fn downstream_pool(self) -> DownstreamPool {
        match self {
            Self::Public | Self::PublicV4 | Self::IspV6 => DownstreamPool::Public,
            _ => DownstreamPool::Private,
        }
    }

    /// Returns the recommended IPv6 profile for this preset.
    ///
    /// All presets return [`Ipv6Profile::Realistic`](crate::lab::Ipv6Profile). Use
    /// [`LabBuilder::ipv6_profile`](crate::LabBuilder::ipv6_profile) with [`Ipv6Profile::Deterministic`](crate::lab::Ipv6Profile::Deterministic) to
    /// override for fast, reproducible tests.
    pub fn recommended_ipv6_profile(self) -> crate::lab::Ipv6Profile {
        crate::lab::Ipv6Profile::Realistic
    }
}

// ─────────────────────────────────────────────
// RouterBuilder
// ─────────────────────────────────────────────

/// Builder for a router node; returned by [`Lab::add_router`](crate::Lab::add_router).
pub struct RouterBuilder {
    pub(crate) inner: Arc<LabInner>,
    pub(crate) lab_span: tracing::Span,
    pub(crate) name: String,
    pub(crate) region: Option<Arc<str>>,
    pub(crate) upstream: Option<NodeId>,
    pub(crate) nat: Option<NatConfig>,
    pub(crate) ip_support: IpSupport,
    pub(crate) nat_v6: NatV6Mode,
    pub(crate) downstream_pool: Option<DownstreamPool>,
    pub(crate) downstream_cidr: Option<Ipv4Net>,
    pub(crate) downlink_condition: Option<LinkCondition>,
    pub(crate) mtu: Option<u32>,
    pub(crate) block_icmp_frag_needed: bool,
    pub(crate) firewall: Firewall,
    pub(crate) ra_enabled: bool,
    pub(crate) ra_interval_secs: u64,
    pub(crate) ra_lifetime_secs: u64,
    pub(crate) result: Result<()>,
}

impl RouterBuilder {
    /// Creates a builder in an error state; `build()` will return this error.
    pub(crate) fn error(
        inner: Arc<LabInner>,
        lab_span: tracing::Span,
        name: &str,
        err: anyhow::Error,
    ) -> Self {
        Self {
            inner,
            lab_span,
            name: name.to_string(),
            region: None,
            upstream: None,
            nat: None,
            ip_support: IpSupport::V4Only,
            nat_v6: NatV6Mode::None,
            downstream_pool: None,
            downstream_cidr: None,
            downlink_condition: None,
            mtu: None,
            block_icmp_frag_needed: false,
            firewall: Firewall::None,
            ra_enabled: RA_DEFAULT_ENABLED,
            ra_interval_secs: RA_DEFAULT_INTERVAL_SECS,
            ra_lifetime_secs: RA_DEFAULT_LIFETIME_SECS,
            result: Err(err),
        }
    }

    /// Places this router in a region, connecting it to the region's bridge.
    ///
    /// The router becomes a sub-router of the region router. For `Nat::None`
    /// routers, a return route is added in the region router's namespace.
    pub fn region(mut self, region: &crate::lab::Region) -> Self {
        if self.result.is_ok() {
            self.region = Some(region.name.clone());
            self.upstream = Some(region.router_id);
        }
        self
    }

    /// Connects this router as a sub-router behind `parent`'s downstream switch.
    ///
    /// Without this, the router attaches directly to the IX switch.
    pub fn upstream(mut self, parent: NodeId) -> Self {
        if self.result.is_ok() {
            self.upstream = Some(parent);
        }
        self
    }

    /// Applies a [`RouterPreset`] that sets NAT, firewall, IP support, and
    /// address pool to match a real-world deployment pattern.
    ///
    /// Individual methods (`.nat()`, `.firewall()`, etc.) called **after**
    /// `preset()` override the preset's values.
    ///
    /// # Example
    /// ```ignore
    /// // Home router with full-cone NAT instead of default port-restricted:
    /// lab.add_router("home")
    ///     .preset(RouterPreset::Home)
    ///     .nat(Nat::Open)
    ///     .build().await?;
    /// ```
    pub fn preset(mut self, p: RouterPreset) -> Self {
        if self.result.is_ok() {
            self.nat = p.nat();
            self.nat_v6 = p.nat_v6();
            self.firewall = p.firewall();
            self.ip_support = p.ip_support();
            self.downstream_pool = Some(p.downstream_pool());
        }
        self
    }

    /// Sets the NAT mode.
    ///
    /// Accepts [`Nat`] presets, a [`NatConfig`], or `None` to disable NAT.
    ///
    /// # Example
    /// ```ignore
    /// lab.add_router("home").nat(Nat::Moderate).build().await?;
    /// lab.add_router("cfg").nat(NatConfig::builder().build()).build().await?;
    /// lab.add_router("direct").nat(None).build().await?;
    /// ```
    pub fn nat<T: Into<Option<NatConfig>>>(mut self, mode: T) -> Self {
        if self.result.is_ok() {
            self.nat = mode.into();
        }
        self
    }

    /// Sets an impairment condition on this router's downlink bridge, affecting
    /// download-direction traffic to all downstream devices.
    ///
    /// Equivalent to calling [`Router::set_downlink_condition`] after build.
    pub fn downlink_condition(mut self, condition: LinkCondition) -> Self {
        if self.result.is_ok() {
            self.downlink_condition = Some(condition);
        }
        self
    }

    /// Sets the MTU on this router's WAN and LAN bridge interfaces.
    ///
    /// Useful for simulating VPN tunnels (e.g. 1420 for WireGuard) or
    /// constrained paths.
    pub fn mtu(mut self, mtu: u32) -> Self {
        if self.result.is_ok() {
            self.mtu = Some(mtu);
        }
        self
    }

    /// Blocks ICMP "fragmentation needed" (type 3, code 4) in the forward chain.
    ///
    /// Simulates a PMTU blackhole middlebox — devices behind this router
    /// will not receive path MTU discovery feedback.
    pub fn block_icmp_frag_needed(mut self) -> Self {
        if self.result.is_ok() {
            self.block_icmp_frag_needed = true;
        }
        self
    }

    /// Sets a firewall preset for this router.
    pub fn firewall(mut self, fw: Firewall) -> Self {
        if self.result.is_ok() {
            self.firewall = fw;
        }
        self
    }

    /// Configures a custom firewall via a builder closure.
    ///
    /// # Example
    /// ```ignore
    /// lab.add_router("fw")
    ///     .firewall_custom(|f| f.allow_tcp(&[80, 443]).allow_udp(&[53]).block_udp())
    ///     .build().await?;
    /// ```
    pub fn firewall_custom(
        mut self,
        f: impl FnOnce(&mut FirewallConfigBuilder) -> &mut FirewallConfigBuilder,
    ) -> Self {
        if self.result.is_ok() {
            let mut builder = FirewallConfigBuilder::default();
            f(&mut builder);
            self.firewall = Firewall::Custom(builder.build());
        }
        self
    }

    /// Sets which IP address families this router supports. Defaults to [`IpSupport::V4Only`].
    pub fn ip_support(mut self, support: IpSupport) -> Self {
        if self.result.is_ok() {
            self.ip_support = support;
        }
        self
    }

    /// Sets the IPv6 NAT mode. Defaults to [`NatV6Mode::None`].
    pub fn nat_v6(mut self, mode: NatV6Mode) -> Self {
        if self.result.is_ok() {
            self.nat_v6 = mode;
        }
        self
    }

    /// Enables or disables router advertisement emission in RA-driven mode.
    ///
    /// In the current implementation, this controls structured RA events and
    /// default-route behavior, not raw ICMPv6 packet emission.
    pub fn ra_enabled(mut self, enabled: bool) -> Self {
        if self.result.is_ok() {
            self.ra_enabled = enabled;
        }
        self
    }

    /// Sets the RA interval in seconds, clamped to at least 1 second.
    ///
    /// This interval drives patchbay's RA event cadence in RA-driven mode.
    pub fn ra_interval_secs(mut self, secs: u64) -> Self {
        if self.result.is_ok() {
            self.ra_interval_secs = secs.max(1);
        }
        self
    }

    /// Sets Router Advertisement lifetime in seconds.
    ///
    /// A value of `0` advertises default-router withdrawal semantics in
    /// patchbay's RA-driven route model.
    pub fn ra_lifetime_secs(mut self, secs: u64) -> Self {
        if self.result.is_ok() {
            self.ra_lifetime_secs = secs;
        }
        self
    }

    /// Overrides the downstream subnet instead of auto-allocating from the pool.
    ///
    /// The gateway address is the `.1` host of the given CIDR. Device addresses
    /// are allocated sequentially starting at `.2`.
    pub fn downstream_cidr(mut self, cidr: Ipv4Net) -> Self {
        if self.result.is_ok() {
            self.downstream_cidr = Some(cidr);
        }
        self
    }

    /// Finalizes the router, creates its namespace and links, and returns a [`Router`] handle.
    pub async fn build(self) -> Result<Router> {
        self.result?;

        // Phase 1: Lock → register topology + extract snapshot → unlock.
        let (id, setup_data) = {
            let mut inner = self.inner.core.lock().unwrap();
            let nat = self.nat;
            let downstream_pool = self.downstream_pool.unwrap_or(if nat.is_none() {
                DownstreamPool::Public
            } else {
                DownstreamPool::Private
            });
            let id = inner.add_router(
                &self.name,
                nat,
                downstream_pool,
                self.region,
                self.ip_support,
                self.nat_v6,
            );
            // Apply builder-level config to the registered RouterData.
            if let Some(r) = inner.router_mut(id) {
                r.cfg.mtu = self.mtu;
                r.cfg.block_icmp_frag_needed = self.block_icmp_frag_needed;
                r.cfg.firewall = self.firewall.clone();
                r.cfg.ra_enabled = self.ra_enabled;
                r.cfg.ra_interval_secs = self.ra_interval_secs.max(1);
                r.cfg.ra_lifetime_secs = self.ra_lifetime_secs;
                r.ra_runtime.set_enabled(self.ra_enabled);
                r.ra_runtime.set_interval_secs(self.ra_interval_secs);
                r.ra_runtime.set_lifetime_secs(self.ra_lifetime_secs);
            }
            let has_v4 = self.ip_support.has_v4();
            let has_v6 = self.ip_support.has_v6();
            // NAT64 needs v4 on the uplink even when IpSupport::V6Only,
            // but downstream devices stay v6-only (no v4 CIDR for them).
            let uplink_needs_v4 = has_v4 || self.nat_v6 == NatV6Mode::Nat64;
            let sub_switch =
                inner.add_switch(&format!("{}-sub", self.name), None, None, None, None);
            // For Nat::None sub-routers in a region, allocate downstream /24
            // from the region's pool instead of the global pool.
            let downstream_cidr = if self.downstream_cidr.is_some() {
                self.downstream_cidr
            } else if downstream_pool == DownstreamPool::Public {
                if let Some(region_name) = inner.router(id).and_then(|r| r.region.clone()) {
                    if inner.regions.contains_key(&region_name) {
                        Some(inner.alloc_region_public_cidr(&region_name)?)
                    } else {
                        None
                    }
                } else {
                    None
                }
            } else {
                None
            };
            inner.connect_router_downlink(id, sub_switch, downstream_cidr)?;
            match self.upstream {
                None => {
                    let ix_ip = if uplink_needs_v4 {
                        Some(inner.alloc_ix_ip_low()?)
                    } else {
                        None
                    };
                    let ix_ip_v6 = if has_v6 {
                        Some(inner.alloc_ix_ip_v6_low()?)
                    } else {
                        None
                    };
                    let ix_sw = inner.ix_sw();
                    inner.connect_router_uplink(id, ix_sw, ix_ip, ix_ip_v6)?;
                }
                Some(parent_id) => {
                    let parent_downlink = inner
                        .router(parent_id)
                        .and_then(|r| r.downlink)
                        .ok_or_else(|| anyhow!("parent router missing downlink switch"))?;
                    let uplink_ip_v4 = if uplink_needs_v4 {
                        Some(inner.alloc_from_switch(parent_downlink)?)
                    } else {
                        None
                    };
                    let uplink_ip_v6 = if has_v6 {
                        Some(inner.alloc_from_switch_v6(parent_downlink)?)
                    } else {
                        None
                    };
                    inner.connect_router_uplink(id, parent_downlink, uplink_ip_v4, uplink_ip_v6)?;
                }
            }

            // Extract snapshot for async setup.
            let router = inner.router(id).unwrap().clone();
            let cfg = &inner.cfg;
            let ix_sw = inner.ix_sw();

            // Upstream info for sub-routers.
            let (
                upstream_owner_ns,
                upstream_bridge,
                upstream_gw,
                upstream_cidr_prefix,
                upstream_gw_v6,
                upstream_cidr_prefix_v6,
            ) = if let Some(uplink) = router.uplink {
                if uplink != ix_sw {
                    let sw = inner.switch(uplink).unwrap();
                    let owner = sw.owner_router.unwrap();
                    let owner_ns = inner.router(owner).unwrap().ns.clone();
                    let bridge = sw.bridge.clone().unwrap_or_else(|| "br-lan".into());
                    let gw = sw.gw;
                    let prefix = sw.cidr.map(|c| c.prefix_len());
                    let gw_v6 = sw.gw_v6;
                    let prefix_v6 = sw.cidr_v6.map(|c| c.prefix_len());
                    (Some(owner_ns), Some(bridge), gw, prefix, gw_v6, prefix_v6)
                } else {
                    (None, None, None, None, None, None)
                }
            } else {
                (None, None, None, None, None, None)
            };

            // Downlink bridge info.
            let downlink_bridge = router.downlink.and_then(|sw_id| {
                let sw = inner.switch(sw_id)?;
                let br = sw.bridge.clone().unwrap_or_else(|| "br-lan".into());
                let v4 = sw.gw.and_then(|gw| Some((gw, sw.cidr?.prefix_len())));
                Some((br, v4))
            });
            let downlink_bridge_v6 = router.downlink.and_then(|sw_id| {
                let sw = inner.switch(sw_id)?;
                Some((sw.gw_v6?, sw.cidr_v6?.prefix_len()))
            });

            // Return route for public downstreams.
            let return_route = if router.uplink == Some(ix_sw)
                && router.cfg.downstream_pool == DownstreamPool::Public
            {
                if let (Some(cidr), Some(via)) = (router.downstream_cidr, router.upstream_ip) {
                    Some((cidr.addr(), cidr.prefix_len(), via))
                } else {
                    None
                }
            } else {
                None
            };
            let mut return_route_v6 = if router.uplink == Some(ix_sw) {
                // IX-level router: return route via this router's IX IP.
                if let (Some(cidr6), Some(via6)) =
                    (router.downstream_cidr_v6, router.upstream_ip_v6)
                {
                    Some((cidr6.addr(), cidr6.prefix_len(), via6))
                } else {
                    None
                }
            } else {
                None
            };

            // For sub-routers with NatV6Mode::None: add routes so that return
            // traffic for the sub-router's ULA subnet can reach it.
            let parent_route_v6 = if let Some(uplink_sw) = router
                .uplink
                .filter(|&u| u != ix_sw && router.cfg.nat_v6 == NatV6Mode::None)
            {
                let parent_id = inner.switch(uplink_sw).and_then(|sw| sw.owner_router);
                // Route in the parent router's ns: sub-router's LAN via sub-router's WAN IP.
                let parent_rt = if let (Some(cidr6), Some(via6), Some(ref owner_ns)) = (
                    router.downstream_cidr_v6,
                    router.upstream_ip_v6,
                    &upstream_owner_ns,
                ) {
                    Some((owner_ns.clone(), cidr6.addr(), cidr6.prefix_len(), via6))
                } else {
                    None
                };
                // Also need a root-ns route via the IX-level ancestor's IX IP.
                if parent_rt.is_some() {
                    if let Some(pid) = parent_id {
                        if let Some(parent_router) = inner.router(pid) {
                            if parent_router.uplink == Some(ix_sw) {
                                // Parent is IX-level; use its IX IP as the root-ns next-hop.
                                if let Some(parent_ix_v6) = parent_router.upstream_ip_v6 {
                                    if let Some(cidr6) = router.downstream_cidr_v6 {
                                        // Overwrite return_route_v6 for root ns
                                        return_route_v6 =
                                            Some((cidr6.addr(), cidr6.prefix_len(), parent_ix_v6));
                                    }
                                }
                            }
                        }
                    }
                }
                parent_rt
            } else {
                None
            };

            // For sub-routers with public downstream: add return route in
            // parent router's NS (e.g. region router) so return traffic can
            // reach this sub-router's downstream /24.
            let parent_route_v4 = if router.uplink.is_some()
                && router.uplink != Some(ix_sw)
                && router.cfg.downstream_pool == DownstreamPool::Public
            {
                if let (Some(cidr), Some(via), Some(ref owner_ns)) = (
                    router.downstream_cidr,
                    router.upstream_ip,
                    &upstream_owner_ns,
                ) {
                    Some((owner_ns.clone(), cidr.addr(), cidr.prefix_len(), via))
                } else {
                    None
                }
            } else {
                None
            };

            let has_v6 = router.cfg.ip_support.has_v6();
            let ra_enabled = router.cfg.ra_enabled;
            let setup_data = RouterSetupData {
                router,
                root_ns: cfg.root_ns.clone(),
                prefix: cfg.prefix.clone(),
                ix_sw,
                ix_br: cfg.ix_br.clone(),
                ix_gw: cfg.ix_gw,
                ix_cidr_prefix: cfg.ix_cidr.prefix_len(),
                upstream_owner_ns,
                upstream_bridge,
                upstream_gw,
                upstream_cidr_prefix,
                return_route,
                downlink_bridge,
                ix_gw_v6: if has_v6 { Some(cfg.ix_gw_v6) } else { None },
                ix_cidr_v6_prefix: if has_v6 {
                    Some(cfg.ix_cidr_v6.prefix_len())
                } else {
                    None
                },
                upstream_gw_v6,
                upstream_cidr_prefix_v6,
                return_route_v6,
                downlink_bridge_v6,
                parent_route_v6,
                parent_route_v4,
                cancel: self.inner.cancel.clone(),
                dad_mode: self.inner.ipv6_dad_mode,
                provisioning_mode: self.inner.ipv6_provisioning_mode,
                ra_enabled,
            };

            (id, setup_data)
        }; // lock released

        // Phase 2: Async network setup (no lock held).
        let netns = &self.inner.netns;
        async { setup_router_async(netns, &setup_data).await }
            .instrument(self.lab_span.clone())
            .await?;

        let router = {
            let inner = self.inner.core.lock().unwrap();
            let r = inner.router(id).unwrap();
            let ix_sw = inner.ix_sw();

            // Resolve upstream router name.
            let upstream_name = r.uplink.and_then(|sw_id| {
                if sw_id == ix_sw {
                    return None;
                }
                let sw = inner.switch(sw_id)?;
                let owner = sw.owner_router?;
                Some(inner.router(owner)?.name.to_string())
            });

            // Resolve downstream bridge name.
            let ds_bridge = r
                .downlink
                .and_then(|sw_id| inner.switch(sw_id)?.bridge.as_ref().map(|b| b.to_string()))
                .unwrap_or_default();

            // Emit RouterAdded event.
            let router_state = RouterState::from_router_data(r, upstream_name, ds_bridge);
            self.inner.emit(LabEventKind::RouterAdded {
                name: r.name.to_string(),
                state: Box::new(router_state),
            });

            // Register ns → name mapping.
            self.inner
                .ns_to_name
                .lock()
                .unwrap()
                .insert(r.ns.to_string(), r.name.to_string());

            Router::new(id, r.name.clone(), r.ns.clone(), Arc::clone(&self.inner))
        };
        if let Some(cond) = self.downlink_condition {
            router.set_downlink_condition(Some(cond)).await?;
        }
        Ok(router)
    }
}

#[cfg(test)]
mod inference_guards {
    //! Compile-only guards: a bare `None` must infer `Option<NatConfig>`
    //! through the `Into<Option<NatConfig>>` bound with no turbofish, matching
    //! the documented `nat(None)` and `set_nat(None)` examples. These functions
    //! are never called; they exist to fail the build if inference regresses.
    use super::*;

    #[allow(dead_code)]
    fn nat_none_infers(b: RouterBuilder) -> RouterBuilder {
        b.nat(None)
    }

    #[allow(dead_code)]
    async fn set_nat_none_infers(r: &Router) {
        let _ = r.set_nat(None).await;
    }
}
