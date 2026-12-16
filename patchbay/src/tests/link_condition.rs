//! Rate limiting, packet loss, latency, presets, and dynamic link changes.

use super::*;

/// Switching default route from clean to impaired path increases RTT.
#[tokio::test(flavor = "current_thread")]
#[traced_test]
async fn route_switch_changes_impairment() -> Result<()> {
    check_caps()?;
    let lab = Lab::new().await?;
    let dc = lab.add_router("dc1").build().await?;
    let isp = lab.add_router("isp1").build().await?;
    let dev = lab
        .add_device("dev1")
        .iface("eth0", dc.id())
        .iface("eth1", isp.id())
        .default_via("eth0")
        .build()
        .await?;

    dev.iface("eth1")
        .unwrap()
        .set_condition(LinkCondition::mobile_4g(), LinkDirection::Egress)
        .await?;

    let dc_ip = dc.uplink_ip().context("no dc uplink ip")?;
    let r = SocketAddr::new(IpAddr::V4(dc_ip), 9200);
    let _r = dc.spawn_reflector(r).await?;

    let fast_rtt = dev.run_sync(move || test_utils::udp_rtt_sync(r))?;

    lab.device_by_name("dev1")
        .unwrap()
        .set_default_route("eth1")
        .await?;
    let slow_rtt = dev.run_sync(move || test_utils::udp_rtt_sync(r))?;

    assert!(
        slow_rtt >= fast_rtt + Duration::from_millis(30),
        "expected slow RTT >= fast + 30ms, fast={fast_rtt:?} slow={slow_rtt:?}"
    );
    Ok(())
}

/// Link down breaks connectivity, link up restores it (UDP and TCP).
#[tokio::test(flavor = "current_thread")]
#[traced_test]
async fn link_down_up() -> Result<()> {
    use strum::IntoEnumIterator;
    let mut port_base = 16_600u16;
    let mut failures = Vec::new();
    for proto in Proto::iter() {
        let result: Result<()> = async {
            let lab = Lab::new().await?;
            let dc = lab.add_router("dc").build().await?;
            let dev = lab.add_device("dev").iface("eth0", dc.id()).build().await?;

            let dc_ip = dc.uplink_ip().context("no dc uplink ip")?;
            let r = SocketAddr::new(IpAddr::V4(dc_ip), port_base);
            let bind = SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0);

            let eth0 = lab.device_by_name("dev").unwrap().iface("eth0").unwrap();
            match proto {
                Proto::Udp => {
                    let _r = dc.spawn_reflector(r).await?;
                    dev.run_sync(move || {
                        test_utils::probe_udp(r, Duration::from_millis(500), Some(bind))
                    })
                    .context("before link_down")?;
                    eth0.link_down().await?;
                    if dev
                        .run_sync(move || {
                            test_utils::probe_udp(r, Duration::from_millis(500), Some(bind))
                        })
                        .is_ok()
                    {
                        bail!("probe should fail after link_down");
                    }
                    eth0.link_up().await?;
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    dev.run_sync(move || {
                        test_utils::probe_udp(r, Duration::from_millis(500), Some(bind))
                    })
                    .context("after link_up")?;
                }
                Proto::Tcp => {
                    dc.spawn(move |_| async move { spawn_tcp_echo_server(r).await })?
                        .await
                        .context("tcp echo server task panicked")??;
                    tokio::time::sleep(Duration::from_millis(200)).await;
                    dev.spawn(move |_| async move { tcp_roundtrip(r).await })?
                        .await
                        .context("tcp roundtrip panicked")?
                        .context("before link_down")?;
                    eth0.link_down().await?;
                    if dev
                        .spawn(move |_| async move { tcp_roundtrip(r).await })?
                        .await
                        .map(|r| r.is_ok())
                        .unwrap_or(false)
                    {
                        bail!("tcp should fail after link_down");
                    }
                    eth0.link_up().await?;
                    tokio::time::sleep(Duration::from_millis(200)).await;
                    dev.spawn(move |_| async move { tcp_roundtrip(r).await })?
                        .await
                        .context("tcp roundtrip panicked")?
                        .context("after link_up")?;
                }
            }
            Ok(())
        }
        .await;
        if let Err(e) = result {
            failures.push(format!("{proto}: {e:#}"));
        }
        port_base += 10;
    }
    if !failures.is_empty() {
        bail!("{} failures:\n{}", failures.len(), failures.join("\n"));
    }
    Ok(())
}

/// Link down then up on a dual-stack device keeps its IPv6 addresses and
/// restores v6 connectivity.
///
/// Linux flushes global IPv6 addresses when a link goes down, so without
/// `keep_addr_on_down` the v6 default route cannot be re-added on link up.
#[tokio::test(flavor = "current_thread")]
#[traced_test]
async fn link_down_up_dual_stack() -> Result<()> {
    check_caps()?;
    let lab = Lab::new().await?;
    let dc = lab
        .add_router("dc")
        .ip_support(IpSupport::DualStack)
        .build()
        .await?;
    let dev = lab.add_device("dev").uplink(dc.id()).build().await?;
    let eth0 = dev.iface("eth0").context("eth0")?;
    let ip6 = eth0.ip6().context("eth0 has no v6 address")?;
    let ll6 = eth0.ll6().context("eth0 has no v6 link-local")?;

    let dc_ip_v6 = dc.uplink_ip_v6().context("no dc v6 uplink ip")?;
    let r = SocketAddr::new(IpAddr::V6(dc_ip_v6), 16_700);
    let _r = dc.spawn_reflector(r).await?;
    dev.run_sync(move || test_utils::udp_roundtrip(r))
        .context("before link_down")?;

    eth0.link_down().await?;
    eth0.link_up().await?;
    tokio::time::sleep(Duration::from_millis(100)).await;

    let addrs = dev.run_sync(|| test_utils::iface_v6_addrs("eth0"))?;
    assert!(
        addrs.contains(&ip6),
        "global v6 {ip6} lost after link_up: {addrs:?}"
    );
    assert!(
        addrs.contains(&ll6),
        "link-local {ll6} lost after link_up: {addrs:?}"
    );

    dev.run_sync(move || test_utils::udp_roundtrip(r))
        .context("after link_up")?;
    Ok(())
}

// ── Rate limiting ────────────────────────────────────────────────────

/// 2 Mbit/s upload cap via tc on device interface.
#[tokio::test(flavor = "current_thread")]
#[traced_test]
async fn rate_tcp_upload() -> Result<()> {
    let lab = Lab::new().await?;
    let dc = lab.add_router("dc").build().await?;
    let dev = lab.add_device("dev").iface("eth0", dc.id()).build().await?;

    dev.iface("eth0")
        .unwrap()
        .set_condition(LinkCondition::new().rate_kbit(2000), LinkDirection::Egress)
        .await?;

    let dc_ip = dc.uplink_ip().context("no dc uplink ip")?;
    let addr = SocketAddr::new(IpAddr::V4(dc_ip), 17_300);

    let sink = dc.spawn_thread(move || tcp_sink(addr))?;
    tokio::time::sleep(Duration::from_millis(100)).await;
    let (_elapsed, kbps) = dev.run_sync(move || tcp_measure_throughput(addr, 256 * 1024))?;
    join_sink(sink)?;

    assert!(kbps >= 1400, "expected ≥ 1400 kbit/s, got {kbps}");
    assert!(kbps <= 3000, "expected ≤ 3000 kbit/s, got {kbps}");
    Ok(())
}

/// 2 Mbit/s download cap via router downlink condition.
#[tokio::test(flavor = "current_thread")]
#[traced_test]
async fn rate_tcp_download() -> Result<()> {
    let lab = Lab::new().await?;
    let dc = lab.add_router("dc").build().await?;
    let dev_id = lab.add_device("dev").iface("eth0", dc.id()).build().await?;

    dc.set_downlink_condition(Some(LinkCondition::new().rate_kbit(2000)))
        .await?;

    let dev_ip = dev_id.ip().unwrap();
    let addr = SocketAddr::new(IpAddr::V4(dev_ip), 17_400);

    let sink = dev_id.spawn_thread(move || tcp_sink(addr))?;
    tokio::time::sleep(Duration::from_millis(100)).await;
    let (_elapsed, kbps) = dc.run_sync(move || tcp_measure_throughput(addr, 256 * 1024))?;
    join_sink(sink)?;

    assert!(kbps >= 1400, "expected ≥ 1400 kbit/s, got {kbps}");
    assert!(kbps <= 3000, "expected ≤ 3000 kbit/s, got {kbps}");
    Ok(())
}

/// 2 Mbit/s upload cap enforced for UDP traffic.
#[tokio::test(flavor = "current_thread")]
#[traced_test]
async fn rate_udp_upload() -> Result<()> {
    use std::time::Instant;
    let lab = Lab::new().await?;
    let dc = lab.add_router("dc").build().await?;
    let dev = lab.add_device("dev").iface("eth0", dc.id()).build().await?;

    dev.iface("eth0")
        .unwrap()
        .set_condition(LinkCondition::new().rate_kbit(2000), LinkDirection::Egress)
        .await?;

    let dc_ip = dc.uplink_ip().context("no dc uplink ip")?;
    let r = SocketAddr::new(IpAddr::V4(dc_ip), 17_500);
    let _r = dc.spawn_reflector(r).await?;

    // ~300 KB at 2 Mbit/s ≈ 1.2 s.
    let start = Instant::now();
    dev.spawn(move |_| async move {
        test_utils::udp_send_recv_count(r, 300, 1024, Duration::from_secs(5)).await
    })?
    .await??;
    let elapsed = start.elapsed();
    assert!(
        elapsed >= Duration::from_millis(1000),
        "expected ≥ 1.0 s for 300 KB at 2 Mbit/s, got {elapsed:?}"
    );
    Ok(())
}

/// 2 Mbit/s download cap enforced for UDP replies.
#[tokio::test(flavor = "current_thread")]
#[traced_test]
async fn rate_udp_download() -> Result<()> {
    use std::time::Instant;
    let lab = Lab::new().await?;
    let dc = lab.add_router("dc").build().await?;
    let dev_id = lab.add_device("dev").iface("eth0", dc.id()).build().await?;

    dc.set_downlink_condition(Some(LinkCondition::new().rate_kbit(2000)))
        .await?;

    let dc_ip = dc.uplink_ip().context("no dc uplink ip")?;
    let r = SocketAddr::new(IpAddr::V4(dc_ip), 17_600);
    let _r = dc.spawn_reflector(r).await?;

    let start = Instant::now();
    dev_id
        .spawn(move |_| async move {
            test_utils::udp_send_recv_count(r, 300, 1024, Duration::from_secs(5)).await
        })?
        .await??;
    let elapsed = start.elapsed();
    assert!(
        elapsed >= Duration::from_millis(1000),
        "expected ≥ 1.0 s for 300 KB download at 2 Mbit/s, got {elapsed:?}"
    );
    Ok(())
}

/// Asymmetric: 1 Mbit/s upload, 4 Mbit/s download.
#[tokio::test(flavor = "current_thread")]
#[traced_test]
async fn rate_asymmetric() -> Result<()> {
    let lab = Lab::new().await?;
    let dc = lab.add_router("dc").build().await?;
    let dev_id = lab.add_device("dev").iface("eth0", dc.id()).build().await?;

    dev_id
        .iface("eth0")
        .unwrap()
        .set_condition(
            LinkCondition::new().rate_kbit(1000),
            // Egress only: cap upload at 1000, download unimpaired by this rule.
            LinkDirection::Egress,
        )
        .await?;

    dc.set_downlink_condition(Some(LinkCondition::new().rate_kbit(4000)))
        .await?;

    let dc_ip = dc.uplink_ip().context("no dc uplink ip")?;
    let up_addr = SocketAddr::new(IpAddr::V4(dc_ip), 17_700);
    let dev_ip = dev_id.ip().unwrap();
    let down_addr = SocketAddr::new(IpAddr::V4(dev_ip), 17_710);

    let sink_up = dc.spawn_thread(move || tcp_sink(up_addr))?;
    tokio::time::sleep(Duration::from_millis(100)).await;
    let (_e, kbps_up) = dev_id.run_sync(move || tcp_measure_throughput(up_addr, 128 * 1024))?;
    join_sink(sink_up)?;

    let sink_down = dev_id.spawn_thread(move || tcp_sink(down_addr))?;
    tokio::time::sleep(Duration::from_millis(100)).await;
    let (_e, kbps_down) = dc.run_sync(move || tcp_measure_throughput(down_addr, 128 * 1024))?;
    join_sink(sink_down)?;

    assert!(
        kbps_up <= 1500,
        "expected upload ≤ 1500 kbit/s, got {kbps_up}"
    );
    assert!(
        kbps_down >= 2000,
        "expected download ≥ 2000 kbit/s, got {kbps_down}"
    );
    Ok(())
}

/// NAT WAN link at 1 Mbit/s is the bottleneck for multi-hop traffic.
#[tokio::test(flavor = "current_thread")]
#[traced_test]
async fn rate_multihop_bottleneck() -> Result<()> {
    let lab = Lab::new().await?;
    let dc = lab.add_router("dc").build().await?;
    let isp = lab.add_router("isp").build().await?;
    let nat = lab
        .add_router("nat")
        .upstream(isp.id())
        .nat(Nat::Moderate)
        .build()
        .await?;
    let dev = lab
        .add_device("dev")
        .iface("eth0", nat.id())
        .build()
        .await?;

    lab.set_link_condition(
        nat.id(),
        isp.id(),
        Some(LinkCondition::new().rate_kbit(1000)),
    )
    .await?;

    let dc_ip = dc.uplink_ip().context("no dc uplink ip")?;
    let addr = SocketAddr::new(IpAddr::V4(dc_ip), 17_800);

    let sink = dc.spawn_thread(move || tcp_sink(addr))?;
    tokio::time::sleep(Duration::from_millis(100)).await;
    let (_e, kbps) = dev.run_sync(move || tcp_measure_throughput(addr, 128 * 1024))?;
    join_sink(sink)?;

    assert!(
        kbps <= 1500,
        "NAT WAN bottleneck: expected ≤ 1500 kbit/s, got {kbps}"
    );
    Ok(())
}

/// Both upload and download at 2 Mbit/s — effective rate ≤ 2 Mbit/s.
#[tokio::test(flavor = "current_thread")]
#[traced_test]
async fn rate_two_hops_stacked() -> Result<()> {
    let lab = Lab::new().await?;
    let dc = lab.add_router("dc").build().await?;
    let dev = lab.add_device("dev").iface("eth0", dc.id()).build().await?;

    dev.iface("eth0")
        .unwrap()
        .set_condition(LinkCondition::new().rate_kbit(2000), LinkDirection::Egress)
        .await?;

    dc.set_downlink_condition(Some(LinkCondition::new().rate_kbit(2000)))
        .await?;

    let dc_ip = dc.uplink_ip().context("no dc uplink ip")?;
    let addr = SocketAddr::new(IpAddr::V4(dc_ip), 17_900);

    let sink = dc.spawn_thread(move || tcp_sink(addr))?;
    tokio::time::sleep(Duration::from_millis(100)).await;
    let (_e, kbps) = dev.run_sync(move || tcp_measure_throughput(addr, 256 * 1024))?;
    join_sink(sink)?;

    assert!(kbps <= 3000, "expected ≤ 3000 kbit/s, got {kbps}");
    Ok(())
}

// ── Packet loss ──────────────────────────────────────────────────────

/// 50% egress loss drops roughly half the outbound packets.
#[tokio::test(flavor = "current_thread")]
#[traced_test]
async fn loss_udp_moderate() -> Result<()> {
    let lab = Lab::new().await?;
    let dc = lab.add_router("dc").build().await?;
    // Build with a clean link so ARP resolves without interference from netem.
    let dev = lab.add_device("dev").iface("eth0", dc.id()).build().await?;

    let dc_ip = dc.uplink_ip().context("no dc uplink ip")?;
    let r = SocketAddr::new(IpAddr::V4(dc_ip), 18_000);
    let _r = dc.spawn_reflector(r).await?;

    // Warmup: populate ARP cache before applying loss.
    dev.run_sync(move || test_utils::probe_udp(r, Duration::from_secs(2), None))
        .context("warmup probe failed")?;

    // Now apply 50% loss on the device egress.
    let default_iface = lab.device_by_name("dev").unwrap().default_iface().unwrap();
    default_iface
        .set_condition(LinkCondition::new().loss_pct(50.0), LinkDirection::Egress)
        .await?;

    // tc netem loss is on the device egress, so ~50% of probes reach the
    // reflector and responses come back unlossed. Wide bounds account for
    // statistical variance.
    let (_, received) = dev
        .spawn(move |_| async move {
            test_utils::udp_send_recv_count(r, 1000, 64, Duration::from_secs(3)).await
        })?
        .await??;
    assert!(
        received >= 100,
        "expected ≥ 100 received at 50% egress loss (of 1000 sent), got {received}"
    );
    assert!(
        received <= 900,
        "expected ≤ 900 received at 50% egress loss (of 1000 sent), got {received}"
    );
    Ok(())
}

/// 90% loss: very few of 100 packets received.
#[tokio::test(flavor = "current_thread")]
#[traced_test]
async fn loss_udp_high() -> Result<()> {
    let lab = Lab::new().await?;
    let dc = lab.add_router("dc").build().await?;
    // Build with a clean link so ARP resolves without interference from netem.
    let dev = lab.add_device("dev").iface("eth0", dc.id()).build().await?;

    let dc_ip = dc.uplink_ip().context("no dc uplink ip")?;
    let r = SocketAddr::new(IpAddr::V4(dc_ip), 18_100);
    let _r = dc.spawn_reflector(r).await?;

    // Warmup: populate ARP cache before applying loss.
    dev.run_sync(move || test_utils::probe_udp(r, Duration::from_secs(2), None))
        .context("warmup probe failed")?;

    // Now apply 90% loss on the device egress.
    let default_iface = lab.device_by_name("dev").unwrap().default_iface().unwrap();
    default_iface
        .set_condition(LinkCondition::new().loss_pct(90.0), LinkDirection::Egress)
        .await?;

    let (_, received) = dev
        .spawn(move |_| async move {
            test_utils::udp_send_recv_count(r, 100, 64, Duration::from_secs(2)).await
        })?
        .await??;
    assert!(
        received <= 30,
        "expected ≤ 30 received at 90% loss, got {received}"
    );
    Ok(())
}

/// TCP delivers all bytes despite 5% loss (retransmissions).
#[tokio::test(flavor = "current_thread")]
#[traced_test]
async fn loss_tcp_integrity() -> Result<()> {
    let lab = Lab::new().await?;
    let dc = lab.add_router("dc").build().await?;
    let dev = lab.add_device("dev").iface("eth0", dc.id()).build().await?;

    dev.iface("eth0")
        .unwrap()
        .set_condition(LinkCondition::new().loss_pct(5.0), LinkDirection::Egress)
        .await?;

    const BYTES: usize = 200 * 1024;
    let dc_ip = dc.uplink_ip().context("no dc uplink ip")?;
    let addr = SocketAddr::new(IpAddr::V4(dc_ip), 18_200);

    let server = dc.spawn_thread(move || {
        use std::io::Write as _;
        let listener = std::net::TcpListener::bind(addr).context("link_condition tcp bind")?;
        let (mut stream, _) = listener.accept()?;
        let data = vec![0xABu8; BYTES];
        stream.write_all(&data)?;
        Ok(())
    })?;
    tokio::time::sleep(Duration::from_millis(100)).await;

    let n = dev.run_sync(move || {
        use std::io::Read as _;
        let mut stream = std::net::TcpStream::connect_timeout(&addr, Duration::from_secs(5))
            .context("link_condition tcp connect")?;
        stream.set_read_timeout(Some(Duration::from_secs(30)))?;
        let mut buf = Vec::with_capacity(BYTES);
        stream.read_to_end(&mut buf)?;
        Ok(buf.len())
    })?;

    server
        .join()
        .map_err(|_| anyhow!("server thread panicked"))??;
    assert_eq!(n, BYTES, "TCP must deliver all bytes despite 5% loss");
    Ok(())
}

/// 30% loss on both upload and download.
#[tokio::test(flavor = "current_thread")]
#[traced_test]
async fn loss_udp_bidirectional() -> Result<()> {
    let lab = Lab::new().await?;
    let dc = lab.add_router("dc").build().await?;
    // Build with a clean link so ARP resolves without interference from netem.
    let dev = lab.add_device("dev").iface("eth0", dc.id()).build().await?;

    let dc_ip = dc.uplink_ip().context("no dc uplink ip")?;
    let r = SocketAddr::new(IpAddr::V4(dc_ip), 18_300);
    let _r = dc.spawn_reflector(r).await?;

    // Warmup: populate ARP cache before applying loss.
    dev.run_sync(move || test_utils::probe_udp(r, Duration::from_secs(2), None))
        .context("warmup probe failed")?;

    // Now apply 30% loss on both upload and download.
    let default_iface = lab.device_by_name("dev").unwrap().default_iface().unwrap();
    default_iface
        .set_condition(LinkCondition::new().loss_pct(30.0), LinkDirection::Egress)
        .await?;

    dc.set_downlink_condition(Some(LinkCondition::new().loss_pct(30.0)))
        .await?;

    // Round-trip delivery ≈ (1-0.3)×(1-0.3) = 49 %; expect < 80.
    let (_, received) = dev
        .spawn(move |_| async move {
            test_utils::udp_send_recv_count(r, 100, 64, Duration::from_secs(3)).await
        })?
        .await??;
    assert!(
        received <= 80,
        "expected < 80 echoes with bidirectional loss, got {received}"
    );
    Ok(())
}

// ── Latency ──────────────────────────────────────────────────────────

/// 20ms upload + 30ms download latency stack to ~50ms one-way.
#[tokio::test(flavor = "current_thread")]
#[traced_test]
async fn latency_upload_download() -> Result<()> {
    let lab = Lab::new().await?;
    let dc = lab.add_router("dc").build().await?;
    let dev = lab.add_device("dev").iface("eth0", dc.id()).build().await?;

    dev.iface("eth0")
        .unwrap()
        .set_condition(LinkCondition::new().latency_ms(20), LinkDirection::Egress)
        .await?;

    dc.set_downlink_condition(Some(LinkCondition::new().latency_ms(30)))
        .await?;

    let dc_ip = dc.uplink_ip().context("no dc uplink ip")?;
    let r = SocketAddr::new(IpAddr::V4(dc_ip), 18_500);
    let _r = dc.spawn_reflector(r).await?;

    let rtt = dev.run_sync(move || test_utils::udp_rtt_sync(r))?;
    assert!(
        rtt >= Duration::from_millis(90),
        "expected RTT ≥ 90ms with 20ms upload + 30ms download, got {rtt:?}"
    );
    Ok(())
}

/// Device latency (20ms) + NAT WAN latency (30ms) stack in multi-hop chain.
#[tokio::test(flavor = "current_thread")]
#[traced_test]
async fn latency_multihop_chain() -> Result<()> {
    let lab = Lab::new().await?;
    let dc = lab.add_router("dc").build().await?;
    let isp = lab.add_router("isp").build().await?;
    let nat = lab
        .add_router("nat")
        .upstream(isp.id())
        .nat(Nat::Moderate)
        .build()
        .await?;
    let dev = lab
        .add_device("dev")
        .iface("eth0", nat.id())
        .build()
        .await?;

    dev.iface("eth0")
        .unwrap()
        .set_condition(LinkCondition::new().latency_ms(20), LinkDirection::Egress)
        .await?;

    lab.set_link_condition(
        nat.id(),
        isp.id(),
        Some(LinkCondition::new().latency_ms(30)),
    )
    .await?;

    let dc_ip = dc.uplink_ip().context("no dc uplink ip")?;
    let r = SocketAddr::new(IpAddr::V4(dc_ip), 18_700);
    let _r = dc.spawn_reflector(r).await?;

    let rtt = dev.run_sync(move || test_utils::udp_rtt_sync(r))?;
    assert!(
        rtt >= Duration::from_millis(90),
        "expected RTT ≥ 90ms for multi-hop chain, got {rtt:?}"
    );
    Ok(())
}

// ── Dynamic changes ──────────────────────────────────────────────────

/// Dynamically decrease rate from 5 Mbit/s to 500 kbit/s at runtime.
#[tokio::test(flavor = "current_thread")]
#[traced_test]
async fn rate_dynamic_decrease() -> Result<()> {
    let lab = Lab::new().await?;
    let dc = lab.add_router("dc").build().await?;
    let dev = lab.add_device("dev").iface("eth0", dc.id()).build().await?;

    dev.iface("eth0")
        .unwrap()
        .set_condition(LinkCondition::new().rate_kbit(5000), LinkDirection::Egress)
        .await?;

    let dc_ip = dc.uplink_ip().context("no dc uplink ip")?;

    let sink = dc.spawn_thread(move || tcp_sink(SocketAddr::new(IpAddr::V4(dc_ip), 18_800)))?;
    tokio::time::sleep(Duration::from_millis(100)).await;
    let (_e, kbps_fast) = dev.run_sync(move || {
        tcp_measure_throughput(SocketAddr::new(IpAddr::V4(dc_ip), 18_800), 256 * 1024)
    })?;
    join_sink(sink)?;

    let default_iface = lab.device_by_name("dev").unwrap().default_iface().unwrap();
    default_iface
        .set_condition(LinkCondition::new().rate_kbit(500), LinkDirection::Egress)
        .await?;

    let sink = dc.spawn_thread(move || tcp_sink(SocketAddr::new(IpAddr::V4(dc_ip), 18_801)))?;
    tokio::time::sleep(Duration::from_millis(100)).await;
    let (_e, kbps_slow) = dev.run_sync(move || {
        tcp_measure_throughput(SocketAddr::new(IpAddr::V4(dc_ip), 18_801), 64 * 1024)
    })?;
    join_sink(sink)?;

    assert!(
        kbps_fast >= 3000,
        "expected fast ≥ 3000 kbit/s, got {kbps_fast}"
    );
    assert!(
        kbps_slow <= 700,
        "expected slow ≤ 700 kbit/s, got {kbps_slow}"
    );
    assert!(
        kbps_slow <= kbps_fast / 4,
        "expected slow ≤ fast/4: slow={kbps_slow} fast={kbps_fast}"
    );
    Ok(())
}

/// Remove link condition at runtime — throughput increases dramatically.
#[tokio::test(flavor = "current_thread")]
#[traced_test]
async fn rate_dynamic_remove() -> Result<()> {
    let lab = Lab::new().await?;
    let dc = lab.add_router("dc").build().await?;
    let dev = lab.add_device("dev").iface("eth0", dc.id()).build().await?;

    dev.iface("eth0")
        .unwrap()
        .set_condition(LinkCondition::new().rate_kbit(1000), LinkDirection::Egress)
        .await?;

    let dc_ip = dc.uplink_ip().context("no dc uplink ip")?;

    let sink = dc.spawn_thread(move || tcp_sink(SocketAddr::new(IpAddr::V4(dc_ip), 18_900)))?;
    tokio::time::sleep(Duration::from_millis(100)).await;
    let (_e, kbps_throttled) = dev.run_sync(move || {
        tcp_measure_throughput(SocketAddr::new(IpAddr::V4(dc_ip), 18_900), 128 * 1024)
    })?;
    join_sink(sink)?;

    let default_iface = lab.device_by_name("dev").unwrap().default_iface().unwrap();
    default_iface.clear_condition(LinkDirection::Both).await?;

    let sink = dc.spawn_thread(move || tcp_sink(SocketAddr::new(IpAddr::V4(dc_ip), 18_901)))?;
    tokio::time::sleep(Duration::from_millis(100)).await;
    let (_e, kbps_free) = dev.run_sync(move || {
        tcp_measure_throughput(SocketAddr::new(IpAddr::V4(dc_ip), 18_901), 256 * 1024)
    })?;
    join_sink(sink)?;

    assert!(
        kbps_free >= kbps_throttled * 3,
        "expected unthrottled ≥ 3× throttled: free={kbps_free} throttled={kbps_throttled}"
    );
    Ok(())
}

/// Add 100ms latency at runtime, then remove it — RTT recovers.
#[tokio::test(flavor = "current_thread")]
#[traced_test]
async fn latency_dynamic_add_remove() -> Result<()> {
    let lab = Lab::new().await?;
    let dc = lab.add_router("dc").build().await?;
    let dev = lab.add_device("dev").iface("eth0", dc.id()).build().await?;

    let dc_ip = dc.uplink_ip().context("no dc uplink ip")?;
    let r = SocketAddr::new(IpAddr::V4(dc_ip), 19_000);
    let _r = dc.spawn_reflector(r).await?;

    let baseline = dev.run_sync(move || test_utils::udp_rtt_sync(r))?;

    let default_iface = lab.device_by_name("dev").unwrap().default_iface().unwrap();
    default_iface
        .set_condition(LinkCondition::new().latency_ms(100), LinkDirection::Egress)
        .await?;
    let high = dev.run_sync(move || test_utils::udp_rtt_sync(r))?;
    assert!(
        high >= baseline + Duration::from_millis(90),
        "expected RTT +90ms after 100ms impair, baseline={baseline:?} high={high:?}"
    );

    default_iface.clear_condition(LinkDirection::Both).await?;
    let recovered = dev.run_sync(move || test_utils::udp_rtt_sync(r))?;
    assert!(
        recovered < baseline + Duration::from_millis(30),
        "expected RTT to recover near baseline, baseline={baseline:?} recovered={recovered:?}"
    );
    Ok(())
}

// ── Presets ──────────────────────────────────────────────────────────

/// Each preset produces expected minimum RTT and loss characteristics.
#[tokio::test(flavor = "current_thread")]
#[traced_test]
async fn presets_rtt_and_loss() -> Result<()> {
    // (preset, min one-way latency ms, loss % to smoke-test). The presets now
    // use bursty Gilbert-Elliott loss, which concentrates drops into rare bursts,
    // so a small sample can see zero loss even at a few percent. We only
    // smoke-test loss on the two presets whose rate is high enough to fire
    // reliably over the sample below, and use a large sample for those.
    let cases: Vec<(LinkCondition, u64, f32)> = vec![
        (LinkCondition::lan(), 0, 0.0),
        (LinkCondition::wifi(), 4, 0.0),
        (LinkCondition::wifi_bad(), 25, 1.5),
        (LinkCondition::mobile_4g(), 25, 0.0),
        (LinkCondition::mobile_3g(), 80, 2.0),
        (LinkCondition::satellite(), 22, 0.0),
        (LinkCondition::satellite_geo(), 300, 0.0),
    ];
    let mut port_base = 19_100u16;
    let mut failures = Vec::new();
    for (preset, min_latency_ms, loss_pct) in cases {
        let result: Result<()> = async {
            let lab = Lab::new().await?;
            let dc = lab.add_router("dc").build().await?;
            let dev = lab.add_device("dev").iface("eth0", dc.id()).build().await?;

            dev.iface("eth0")
                .unwrap()
                .set_condition(preset, LinkDirection::Egress)
                .await?;

            let dc_ip = dc.uplink_ip().context("no dc uplink ip")?;
            let r = SocketAddr::new(IpAddr::V4(dc_ip), port_base);
            let _r = dc.spawn_reflector(r).await?;

            let rtt = dev.run_sync(move || test_utils::udp_rtt_sync(r))?;
            if rtt < Duration::from_millis(min_latency_ms) {
                bail!("preset {preset:?}: expected RTT ≥ {min_latency_ms}ms, got {rtt:?}");
            }
            if loss_pct > 0.0 {
                // Large enough that bursty loss at ~1.5% or more reliably drops at
                // least one packet (P(zero loss) is well under 0.1%).
                let total = 5000usize;
                let (_, received) = dev
                    .spawn(move |_| async move {
                        test_utils::udp_send_recv_count(r, total, 64, Duration::from_secs(8)).await
                    })?
                    .await??;
                if received == total {
                    bail!(
                        "preset {preset:?}: expected some loss at {loss_pct}%, got {received}/{total}"
                    );
                }
            }
            Ok(())
        }
        .await;
        if let Err(e) = result {
            failures.push(format!("{preset:?}: {e:#}"));
        }
        port_base += 10;
    }
    if !failures.is_empty() {
        bail!("{} failures:\n{}", failures.len(), failures.join("\n"));
    }
    Ok(())
}

/// Every preset carries finite (non-NaN) percentages and a matching label.
#[test]
fn presets_have_valid_values() {
    let presets = [
        LinkCondition::lan(),
        LinkCondition::wifi(),
        LinkCondition::wifi_bad(),
        LinkCondition::mobile_4g(),
        LinkCondition::mobile_3g(),
        LinkCondition::satellite(),
        LinkCondition::satellite_geo(),
    ];
    for preset in presets {
        assert!(!preset.loss_pct.is_nan(), "{preset:?}: loss_pct is NaN");
        assert!(
            !preset.reorder_pct.is_nan(),
            "{preset:?}: reorder_pct is NaN"
        );
        assert!(
            !preset.duplicate_pct.is_nan(),
            "{preset:?}: duplicate_pct is NaN"
        );
        assert!(
            !preset.corrupt_pct.is_nan(),
            "{preset:?}: corrupt_pct is NaN"
        );
        assert!(preset.label.is_some(), "{preset:?}: preset carries a label");
    }
    // `new()` is the unimpaired baseline; `lan()` adds a small switch-hop delay.
    assert_eq!(LinkCondition::new().latency_ms, 0);
    assert_eq!(LinkCondition::lan().latency_ms, 1);
}

/// Router builder's downlink_condition applies latency at build time.
#[tokio::test(flavor = "current_thread")]
#[traced_test]
async fn downlink_builder_latency() -> Result<()> {
    check_caps()?;
    let lab = Lab::new().await?;
    let dc = lab
        .add_router("dc")
        .downlink_condition(LinkCondition::new().latency_ms(50))
        .build()
        .await?;
    let dev = lab.add_device("dev").iface("eth0", dc.id()).build().await?;

    let dc_ip = dc.uplink_ip().context("no dc uplink ip")?;
    let r = SocketAddr::new(IpAddr::V4(dc_ip), 19_200);
    let _r = dc.spawn_reflector(r).await?;

    let rtt = dev.run_sync(move || test_utils::udp_rtt_sync(r))?;
    assert!(
        rtt >= Duration::from_millis(30),
        "expected RTT >= 30ms from builder downlink impairment, got {rtt:?}"
    );
    Ok(())
}

/// TOML config with manual impair values deserializes correctly.
#[test]
fn manual_preset_deserialize() -> Result<()> {
    let cfg = r#"
[[router]]
name = "dc1"
region = "eu"

[device.dev1.eth0]
gateway = "dc1"
impair = { rate_kbit = 5000, loss_pct = 1.5, latency_ms = 40 }
"#;
    let parsed: config::LabConfig = toml::from_str(cfg)?;
    let dev1 = parsed.device.get("dev1").context("missing dev1")?;
    let eth0 = dev1.get("eth0").context("missing eth0")?;
    let impair: LinkCondition = eth0
        .get("impair")
        .context("missing impair")?
        .clone()
        .try_into()
        .map_err(|e: toml::de::Error| anyhow!("{}", e))?;
    assert_eq!(impair.rate_kbit, Some(5000));
    assert!((impair.loss_pct - 1.5).abs() < f32::EPSILON);
    assert_eq!(impair.latency_ms, 40);
    Ok(())
}

/// Dynamically change loss rate at runtime: start with 0% loss (all packets
/// arrive), add 90% loss (most dropped), then remove (all arrive again).
#[tokio::test(flavor = "current_thread")]
#[traced_test]
async fn loss_dynamic_change() -> Result<()> {
    let lab = Lab::new().await?;
    let dc = lab.add_router("dc").build().await?;
    let dev = lab.add_device("dev").iface("eth0", dc.id()).build().await?;

    let dc_ip = dc.uplink_ip().context("no dc uplink ip")?;
    let r = SocketAddr::new(IpAddr::V4(dc_ip), 20_500);
    let _r = dc.spawn_reflector(r).await?;

    // Baseline: no loss, all 50 packets should arrive.
    let (_, recv_baseline) = dev
        .spawn(move |_| async move {
            test_utils::udp_send_recv_count(r, 50, 64, Duration::from_secs(3)).await
        })?
        .await??;
    assert!(
        recv_baseline >= 45,
        "expected ≥ 45/50 with no loss, got {recv_baseline}"
    );

    // Apply 90% loss.
    let default_iface = lab.device_by_name("dev").unwrap().default_iface().unwrap();
    default_iface
        .set_condition(LinkCondition::new().loss_pct(90.0), LinkDirection::Egress)
        .await?;

    let (_, recv_lossy) = dev
        .spawn(move |_| async move {
            test_utils::udp_send_recv_count(r, 50, 64, Duration::from_secs(3)).await
        })?
        .await??;
    assert!(
        recv_lossy <= 15,
        "expected ≤ 15/50 with 90% loss, got {recv_lossy}"
    );

    // Remove loss.
    default_iface.clear_condition(LinkDirection::Both).await?;

    let (_, recv_recovered) = dev
        .spawn(move |_| async move {
            test_utils::udp_send_recv_count(r, 50, 64, Duration::from_secs(3)).await
        })?
        .await??;
    assert!(
        recv_recovered >= 45,
        "expected ≥ 45/50 after removing loss, got {recv_recovered}"
    );
    Ok(())
}

// ── Direction permutations ──────────────────────────────────────────

/// Measure median UDP round-trip time over `n` probes (blocking).
fn median_udp_rtt_sync(reflector: SocketAddr, n: usize) -> Result<Duration> {
    let sock = std::net::UdpSocket::bind("0.0.0.0:0").context("median_rtt bind")?;
    sock.set_read_timeout(Some(Duration::from_secs(2)))?;
    let mut buf = [0u8; 256];
    let mut samples = Vec::with_capacity(n);
    for _ in 0..n {
        let start = Instant::now();
        sock.send_to(b"PING", reflector)?;
        let _ = sock.recv_from(&mut buf)?;
        samples.push(start.elapsed());
        // Small gap to avoid burst effects.
        thread::sleep(Duration::from_millis(5));
    }
    samples.sort();
    Ok(samples[samples.len() / 2])
}

/// Egress, ingress, and both directions produce expected RTT differences.
#[tokio::test(flavor = "current_thread")]
#[traced_test]
async fn direction_permutations() -> Result<()> {
    check_caps()?;

    let lab = Lab::new().await?;
    let dc = lab.add_router("dc").build().await?;
    let sender = lab
        .add_device("sender")
        .iface("eth0", dc.id())
        .build()
        .await?;
    let receiver = lab
        .add_device("receiver")
        .iface("eth0", dc.id())
        .build()
        .await?;

    let recv_ip = receiver.ip().unwrap();
    let reflector_addr = SocketAddr::new(IpAddr::V4(recv_ip), 21_000);
    let _r = receiver.spawn_reflector(reflector_addr).await?;

    // Use 500ms latency so single-direction (~500ms) and both-direction (~1000ms)
    // are far enough apart that no CI jitter can confuse them. Each assertion uses
    // a ±150ms tolerance around the expected value.
    let latency_ms = 500;
    let condition = LinkCondition::new().latency_ms(latency_ms);

    // Baseline: no impairment, RTT should be near zero.
    let rtt_ms = sender
        .run_sync(move || median_udp_rtt_sync(reflector_addr, 5).map(|d| d.as_millis() as u64))
        .context("baseline")?;
    assert!(
        rtt_ms < 100,
        "baseline RTT should be < 100ms, got {rtt_ms}ms"
    );

    let sender_eth0 = sender.iface("eth0").unwrap();

    // ── Egress only ──
    // Outbound packets delayed 500ms, inbound clean. RTT ~ 500ms.
    sender_eth0
        .set_condition(condition, LinkDirection::Egress)
        .await?;
    let egress_rtt = sender
        .run_sync(move || median_udp_rtt_sync(reflector_addr, 7).map(|d| d.as_millis() as u64))
        .context("egress")?;
    assert!(
        (350..750).contains(&egress_rtt),
        "egress-only RTT should be ~500ms (350-750), got {egress_rtt}ms"
    );
    sender_eth0.clear_condition(LinkDirection::Both).await?;

    // ── Ingress only ──
    // Inbound packets delayed 500ms, outbound clean. RTT ~ 500ms.
    sender_eth0
        .set_condition(condition, LinkDirection::Ingress)
        .await?;
    let ingress_rtt = sender
        .run_sync(move || median_udp_rtt_sync(reflector_addr, 7).map(|d| d.as_millis() as u64))
        .context("ingress")?;
    assert!(
        (350..750).contains(&ingress_rtt),
        "ingress-only RTT should be ~500ms (350-750), got {ingress_rtt}ms"
    );
    sender_eth0.clear_condition(LinkDirection::Both).await?;

    // ── Both directions ──
    // Both paths delayed 500ms each. RTT ~ 1000ms.
    // The lower bound (800) is above the single-direction upper bound (750),
    // so this proves both directions are actually impaired.
    sender_eth0
        .set_condition(condition, LinkDirection::Both)
        .await?;
    let both_rtt = sender
        .run_sync(move || median_udp_rtt_sync(reflector_addr, 7).map(|d| d.as_millis() as u64))
        .context("both")?;
    assert!(
        (800..1300).contains(&both_rtt),
        "both-direction RTT should be ~1000ms (800-1300), got {both_rtt}ms"
    );

    // Verify that both > egress and both > ingress (proves additivity).
    assert!(
        both_rtt > egress_rtt && both_rtt > ingress_rtt,
        "both ({both_rtt}ms) should exceed egress ({egress_rtt}ms) and ingress ({ingress_rtt}ms)"
    );

    sender_eth0.clear_condition(LinkDirection::Both).await?;

    Ok(())
}

/// Bidirectional impairment between two devices is achieved by calling
/// `Lab::set_link_condition` once per device-router link. Each call applies
/// netem on the device interface's egress qdisc, so impairing both the
/// sender's and receiver's link doubles the observed round-trip latency.
///
/// This is the Lab-level pattern for bidirectional impairment — call once per
/// side rather than using `LinkDirection::Both` (which is only available on
/// [`Device::set_link_condition`]).
#[tokio::test(flavor = "current_thread")]
#[traced_test]
async fn lab_bidirectional_via_two_calls() -> Result<()> {
    check_caps()?;

    let lab = Lab::new().await?;
    let dc = lab.add_router("dc").build().await?;
    let sender = lab
        .add_device("sender")
        .iface("eth0", dc.id())
        .build()
        .await?;
    let receiver = lab
        .add_device("receiver")
        .iface("eth0", dc.id())
        .build()
        .await?;

    let recv_ip = receiver.ip().unwrap();
    let reflector_addr = SocketAddr::new(IpAddr::V4(recv_ip), 19_100);
    let _r = receiver.spawn_reflector(reflector_addr).await?;

    let condition = LinkCondition::new().latency_ms(500);

    // Baseline: no impairment. RTT should be well under 100ms.
    let baseline = sender.run_sync(move || test_utils::udp_rtt_sync(reflector_addr))?;
    assert!(
        baseline < Duration::from_millis(100),
        "baseline RTT should be < 100ms, got {baseline:?}"
    );

    // Impair sender's link only. Netem applies to egress, so the outgoing
    // packet from sender is delayed 500ms, but the reply arrives unimpaired.
    // RTT ~ 500ms.
    lab.set_link_condition(sender.id(), dc.id(), Some(condition))
        .await?;
    let one_side = sender
        .run_sync(move || test_utils::udp_rtt_sync(reflector_addr))?
        .as_millis() as u64;
    assert!(
        (300..800).contains(&one_side),
        "one-side RTT should be ~500ms (300-800), got {one_side}ms"
    );

    // Also impair receiver's link. Now the reply from receiver is also
    // delayed 500ms on its egress. RTT ~ 1000ms (500ms each way).
    lab.set_link_condition(receiver.id(), dc.id(), Some(condition))
        .await?;
    let both_sides = sender
        .run_sync(move || test_utils::udp_rtt_sync(reflector_addr))?
        .as_millis() as u64;
    assert!(
        (800..1300).contains(&both_sides),
        "both-sides RTT should be ~1000ms (800-1300), got {both_sides}ms"
    );

    // Impairing the second link added measurably more latency.
    assert!(
        both_sides > one_side,
        "both-sides ({both_sides}ms) should exceed one-side ({one_side}ms)"
    );

    Ok(())
}

// ── Carrier ──────────────────────────────────────────────────────────

/// Carrier down behaves like a pulled cable: the interface stays up with its
/// addresses and routes, traffic stops, and carrier up restores it without
/// re-adding anything. The ingress condition on the router-side veth
/// survives the flap.
#[tokio::test(flavor = "current_thread")]
#[traced_test]
async fn carrier_down_up() -> Result<()> {
    check_caps()?;
    let lab = Lab::new().await?;
    let dc = lab
        .add_router("dc")
        .ip_support(IpSupport::DualStack)
        .build()
        .await?;
    let dev = lab.add_device("dev").uplink(dc.id()).build().await?;
    let eth0 = dev.iface("eth0").context("eth0")?;
    let ip6 = eth0.ip6().context("eth0 has no v6 address")?;
    eth0.set_condition(LinkCondition::new().latency_ms(40), LinkDirection::Ingress)
        .await?;

    let r4 = SocketAddr::new(IpAddr::V4(dc.uplink_ip().context("dc v4")?), 16_720);
    let r6 = SocketAddr::new(IpAddr::V6(dc.uplink_ip_v6().context("dc v6")?), 16_721);
    let _r4 = dc.spawn_reflector(r4).await?;
    let _r6 = dc.spawn_reflector(r6).await?;
    for r in [r4, r6] {
        dev.run_sync(move || test_utils::udp_roundtrip(r))
            .with_context(|| format!("{r} before carrier_down"))?;
    }

    eth0.carrier_down().await?;
    let link = ip_output(&dev, &["link", "show", "eth0"])?;
    assert!(link.contains("NO-CARRIER"), "expected NO-CARRIER: {link}");
    assert!(link.contains(",UP"), "expected admin up: {link}");
    let addrs = ip_output(&dev, &["addr", "show", "eth0"])?;
    assert!(addrs.contains(&ip6.to_string()), "v6 address lost: {addrs}");
    let routes = ip_output(&dev, &["-6", "route", "show", "default"])?;
    assert!(
        routes.contains("linkdown"),
        "v6 default route lost: {routes}"
    );
    for r in [r4, r6] {
        let probe =
            dev.run_sync(move || test_utils::probe_udp(r, Duration::from_millis(300), None));
        assert!(probe.is_err(), "{r} reachable while carrier is down");
    }

    eth0.carrier_up().await?;
    tokio::time::sleep(Duration::from_millis(100)).await;
    for r in [r4, r6] {
        dev.run_sync(move || test_utils::udp_roundtrip(r))
            .with_context(|| format!("{r} after carrier_up"))?;
    }
    let rtt = dev.run_sync(move || test_utils::udp_rtt_sync(r4))?;
    assert!(
        rtt >= Duration::from_millis(40),
        "ingress latency lost after carrier_up: {rtt:?}"
    );
    Ok(())
}

/// Carrier changes need a router-side peer, so dummy interfaces reject them.
#[tokio::test(flavor = "current_thread")]
#[traced_test]
async fn carrier_down_dummy_fails() -> Result<()> {
    check_caps()?;
    let lab = Lab::new().await?;
    let dc = lab.add_router("dc").build().await?;
    let dev = lab
        .add_device("dev")
        .iface("eth0", dc.id())
        .iface("docker0", IfaceConfig::dummy())
        .build()
        .await?;
    let docker0 = dev.iface("docker0").context("docker0")?;
    assert!(docker0.carrier_down().await.is_err());
    assert!(docker0.carrier_up().await.is_err());
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
#[traced_test]
async fn a_seed_reaches_the_netem() -> Result<()> {
    check_caps()?;
    let lab = Lab::new().await?;
    let dc = lab.add_router("dc1").build().await?;
    let dev = lab
        .add_device("dev1")
        .iface("eth0", dc.id())
        .build()
        .await?;
    let cond = LinkCondition::new()
        .latency_ms(5)
        .bursty_loss(1.0)
        .seed(4242);
    dev.iface("eth0")
        .context("eth0")?
        .set_condition(cond, LinkDirection::Egress)
        .await?;
    let shown = dev.run_sync(|| {
        let out = std::process::Command::new("tc")
            .args(["-j", "qdisc", "show", "dev", "eth0"])
            .output()?;
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    })?;
    assert!(shown.contains("\"seed\":4242"), "{shown}");
    Ok(())
}

/// Applies a delay distribution and slots, so a missing `/usr/share/tc/*.dist`
/// table or a `tc` without slot support fails here.
#[tokio::test(flavor = "current_thread")]
#[traced_test]
async fn distributions_and_slots_reach_the_netem() -> Result<()> {
    check_caps()?;
    let lab = Lab::new().await?;
    let dc = lab.add_router("dc1").build().await?;
    let dev = lab
        .add_device("dev1")
        .iface("eth0", dc.id())
        .build()
        .await?;
    let cond = LinkCondition::new()
        .latency_ms(5)
        .jitter_ms(2)
        .jitter_dist(DelayDist::ParetoNormal)
        .slots(
            Slots::new(4.0)
                .jitter_ms(1.0)
                .dist(DelayDist::Pareto)
                .bytes(15_000)
                .packets(8),
        );
    dev.iface("eth0")
        .context("eth0")?
        .set_condition(cond, LinkDirection::Egress)
        .await?;
    let shown = dev.run_sync(|| {
        let out = std::process::Command::new("tc")
            .args(["-j", "qdisc", "show", "dev", "eth0"])
            .output()?;
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    })?;
    assert!(shown.contains("\"slot\":{"), "{shown}");
    assert!(shown.contains("\"bytes\":15000"), "{shown}");
    assert!(shown.contains("\"packets\":8"), "{shown}");
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
#[traced_test]
async fn a_rejected_condition_is_an_error() -> Result<()> {
    check_caps()?;
    let lab = Lab::new().await?;
    let isp = lab.add_router("isp1").build().await?;
    let home = lab.add_router("home1").upstream(isp.id()).build().await?;
    let dev = lab
        .add_device("dev1")
        .iface("eth0", home.id())
        .build()
        .await?;
    let rejected = LinkCondition::new().slots(Slots::new(1.0).bytes(u32::MAX));
    let eth0 = dev.iface("eth0").context("eth0")?;
    eth0.set_condition(LinkCondition::lan(), LinkDirection::Both)
        .await?;
    let invalid = LinkCondition::new().latency_ms(10).rate_kbit(0);
    assert!(eth0
        .set_condition(invalid, LinkDirection::Both)
        .await
        .is_err());
    assert_eq!(eth0.egress(), Some(LinkCondition::lan()));
    assert_eq!(eth0.ingress(), Some(LinkCondition::lan()));
    assert!(eth0
        .set_condition(rejected, LinkDirection::Egress)
        .await
        .is_err());
    assert_eq!(eth0.egress(), None);
    let egress = eth0.qdisc_stats(LinkDirection::Egress).await?;
    assert!(egress.iter().all(|q| q.kind != "netem"), "{egress:?}");
    assert!(eth0
        .set_condition(rejected, LinkDirection::Ingress)
        .await
        .is_err());
    assert_eq!(eth0.ingress(), None);
    assert!(lab
        .set_link_condition(home.id(), isp.id(), Some(rejected))
        .await
        .is_err());
    assert!(home.set_downlink_condition(Some(rejected)).await.is_err());
    assert!(lab
        .add_device("dev2")
        .iface(
            "eth0",
            IfaceConfig::routed(home.id()).condition(rejected, LinkDirection::Ingress),
        )
        .build()
        .await
        .is_err());
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
#[traced_test]
async fn both_keeps_the_egress_when_the_ingress_fails() -> Result<()> {
    check_caps()?;
    let lab = Lab::new().await?;
    let home = lab.add_router("home1").build().await?;
    let dev = lab
        .add_device("dev1")
        .iface("eth0", home.id())
        .build()
        .await?;
    let eth0 = dev.iface("eth0").context("eth0")?;
    eth0.set_condition(LinkCondition::lan(), LinkDirection::Both)
        .await?;
    home.run_sync(|| {
        let ip = |args: &[&str]| -> Result<()> {
            let status = std::process::Command::new("ip").args(args).status()?;
            anyhow::ensure!(status.success(), "ip {args:?} failed");
            Ok(())
        };
        let shown = std::process::Command::new("ip")
            .args(["-j", "link", "show"])
            .output()?;
        let links: serde_json::Value = serde_json::from_slice(&shown.stdout)?;
        let gw = links
            .as_array()
            .context("ip's links")?
            .iter()
            .filter_map(|l| l["ifname"].as_str())
            .find(|name| {
                name.strip_prefix('v')
                    .is_some_and(|idx| idx.parse::<u64>().is_ok())
            })
            .context("no gateway veth")?;
        ip(&["link", "set", gw, "down"])?;
        ip(&["link", "set", gw, "name", "moved"])
    })?;
    assert!(eth0
        .set_condition(LinkCondition::wifi(), LinkDirection::Both)
        .await
        .is_err());
    assert_eq!(eth0.egress(), Some(LinkCondition::wifi()));
    assert_eq!(eth0.ingress(), None);
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
#[traced_test]
async fn in_order_reaches_the_netem() -> Result<()> {
    check_caps()?;
    let lab = Lab::new().await?;
    let dc = lab.add_router("dc1").build().await?;
    let dev = lab
        .add_device("dev1")
        .iface("eth0", dc.id())
        .build()
        .await?;
    let cond = LinkCondition::wifi().in_order(true);
    dev.iface("eth0")
        .context("eth0")?
        .set_condition(cond, LinkDirection::Egress)
        .await?;
    let shown = dev.run_sync(|| {
        let out = std::process::Command::new("tc")
            .args(["-j", "qdisc", "show", "dev", "eth0"])
            .output()?;
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    })?;
    assert!(shown.contains("\"rate\":{\"rate\":1250000000"), "{shown}");
    assert!(shown.contains("\"kind\":\"tbf\""), "{shown}");
    Ok(())
}

fn netem_seeds(dev: Option<&str>) -> Result<Vec<u64>> {
    let mut tc = std::process::Command::new("tc");
    tc.args(["-j", "qdisc", "show"]);
    if let Some(dev) = dev {
        tc.args(["dev", dev]);
    }
    let shown: serde_json::Value = serde_json::from_slice(&tc.output()?.stdout)?;
    let seeds = shown
        .as_array()
        .context("tc's qdiscs")?
        .iter()
        .filter_map(|q| q["options"]["seed"].as_u64())
        .collect();
    Ok(seeds)
}

#[tokio::test(flavor = "current_thread")]
#[traced_test]
async fn a_lab_seed_seeds_every_netem_the_same_in_every_lab() -> Result<()> {
    check_caps()?;
    let mut runs = Vec::new();
    for _ in 0..2 {
        let lab = Lab::builder().seed(7).build().await?;
        assert_eq!(lab.seed(), Some(7));
        let isp = lab.add_router("isp").build().await?;
        let home = lab
            .add_router("home")
            .upstream(isp.id())
            .downlink_condition(LinkCondition::wifi())
            .build()
            .await?;
        let dev = lab
            .add_device("dev")
            .iface(
                "eth0",
                IfaceConfig::routed(home.id())
                    .condition(LinkCondition::wifi(), LinkDirection::Egress),
            )
            .iface(
                "eth1",
                IfaceConfig::routed(home.id())
                    .condition(LinkCondition::wifi().seed(3), LinkDirection::Egress),
            )
            .build()
            .await?;
        lab.set_link_condition(home.id(), isp.id(), Some(LinkCondition::wifi()))
            .await?;
        let eth0 = dev.run_sync(|| netem_seeds(Some("eth0")))?;
        let eth1 = dev.run_sync(|| netem_seeds(Some("eth1")))?;
        let home = home.run_sync(|| netem_seeds(None))?;
        assert_eq!(eth1, [3]);
        assert_eq!(eth0.len(), 1);
        assert_eq!(home.len(), 2, "{home:?}");
        assert!(!home.contains(&eth0[0]));
        runs.push((eth0, home));
    }
    assert_eq!(runs[0], runs[1]);
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
#[traced_test]
async fn a_condition_event_carries_the_applied_seed() -> Result<()> {
    check_caps()?;
    let lab = Lab::builder().seed(7).build().await?;
    let home = lab.add_router("home").build().await?;
    let dev = lab
        .add_device("dev")
        .iface("eth0", home.id())
        .build()
        .await?;
    let mut events = lab.subscribe();
    dev.iface("eth0")
        .context("eth0")?
        .set_condition(LinkCondition::wifi(), LinkDirection::Egress)
        .await?;
    let applied = dev.run_sync(|| netem_seeds(Some("eth0")))?;
    assert_eq!(applied.len(), 1);
    loop {
        if let LabEventKind::LinkConditionChanged { egress, .. } = events.recv().await?.kind {
            assert_eq!(egress.and_then(|c| c.seed), applied.first().copied());
            break;
        }
    }
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
#[traced_test]
async fn qdisc_stats_count_each_way() -> Result<()> {
    check_caps()?;
    let lab = Lab::new().await?;
    let isp = lab.add_router("isp").build().await?;
    let home = lab.add_router("home").upstream(isp.id()).build().await?;
    let dev = lab
        .add_device("dev")
        .iface("eth0", home.id())
        .build()
        .await?;
    let gw = home.uplink_ip().context("no home uplink ip")?;
    let r = SocketAddr::new(IpAddr::V4(gw), 18_100);
    let _r = home.spawn_reflector(r).await?;
    dev.run_sync(move || test_utils::probe_udp(r, Duration::from_secs(2), None))?;
    let eth0 = dev.iface("eth0").context("eth0")?;
    eth0.set_condition(
        LinkCondition::wifi().random_loss(100.0),
        LinkDirection::Egress,
    )
    .await?;
    home.set_downlink_condition(Some(LinkCondition::lan()))
        .await?;
    lab.set_link_condition(home.id(), isp.id(), Some(LinkCondition::lan()))
        .await?;
    dev.run_sync(move || {
        let socket = std::net::UdpSocket::bind("0.0.0.0:0")?;
        for _ in 0..10 {
            socket.send_to(b"x", r)?;
        }
        Ok(())
    })?;
    let egress = eth0.qdisc_stats(LinkDirection::Egress).await?;
    let kinds: Vec<&str> = egress.iter().map(|q| q.kind.as_str()).collect();
    assert_eq!(kinds, ["netem", "tbf"]);
    assert!(egress[0].drops >= 10, "{egress:?}");
    let ingress = eth0.qdisc_stats(LinkDirection::Ingress).await?;
    assert!(ingress.iter().all(|q| q.kind != "netem"), "{ingress:?}");
    assert!(eth0.qdisc_stats(LinkDirection::Both).await.is_err());
    assert_eq!(home.downlink_qdisc_stats().await?[0].kind, "netem");
    assert_eq!(
        lab.link_qdisc_stats(home.id(), isp.id()).await?[0].kind,
        "netem"
    );
    Ok(())
}
