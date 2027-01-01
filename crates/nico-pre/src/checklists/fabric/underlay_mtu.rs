/*
 * SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
 * SPDX-License-Identifier: Apache-2.0
 *
 * Licensed under the Apache License, Version 2.0 (the "License");
 * you may not use this file except in compliance with the License.
 * You may obtain a copy of the License at
 *
 * http://www.apache.org/licenses/LICENSE-2.0
 *
 * Unless required by applicable law or agreed to in writing, software
 * distributed under the License is distributed on an "AS IS" BASIS,
 * WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
 * See the License for the specific language governing permissions and
 * limitations under the License.
 */

//! `fabric.underlay.mtu`: the fabric carries a site controller's largest packet, with the 50
//! bytes VXLAN adds to it, along the tunnels the control plane uses.
//!
//! A control-plane DPU places its site controller's link in one VRF, the control-plane VRF, and
//! sends everything that leaves it in VXLAN: to the other site controllers, to the managed
//! hosts' BMC and in-band segments, to the admin segment, to the host `nico-pre` runs on, and
//! to whatever the default route reaches. The site controllers' own out-of-band segments are
//! not a destination: the control plane is not to reach them (`fabric.cp-oob.isolation`). Each of those is a tunnel from the DPU's tunnel address to the tunnel endpoint the
//! VRF's route names, and the fabric between the two has to carry the site controller's MTU
//! plus the overhead. A site controller cannot test this: it cannot send above its own MTU. The
//! DPU can, since its uplinks carry 9216 bytes.
//!
//! The check starts from what the control plane must reach, which the site definition states.
//! For each destination it asks FRR on the DPU for the route in the control-plane VRF, takes
//! the tunnel endpoints of that route, and runs `ping` inside the HBN container, from the DPU's
//! own tunnel address with fragmentation forbidden, to each of them. The packet is a plain echo
//! between the two tunnel addresses, the path a VXLAN packet takes.
//!
//! A second, larger packet follows: the largest segment MTU plus the overhead. No packet of the
//! control plane is that large. It is what managed hosts, which are told the MTU of their
//! segment, need from the fabric, and their traffic shares switches with these tunnels: a drop
//! there is a sign, not a proof, so it is a warning.
//!
//! A switch often drops an echo that follows another closely, so one lost packet is not a
//! finding: a size is tried three times, a second apart. An endpoint that does not answer a
//! small packet does not answer `ping` and is not measured.

use std::net::{IpAddr, Ipv4Addr};
use std::time::Duration;

use eyre::eyre;
use serde_json::Value;

use super::{frr, own_host};
use crate::derived_values;
use crate::harness::{Ctx, Outcome};
use crate::probe::{self, Runner, Target};
use crate::sitedef::SiteDef;

/// The bytes VXLAN adds to a packet over an IPv4 underlay: the outer IP, UDP and VXLAN headers
/// and the inner Ethernet header.
const VXLAN_OVERHEAD: u32 = 50;
/// The IP and ICMP headers of an echo request, which `ping -s` does not count.
const ECHO_HEADERS: u32 = 28;
/// How often a size is sent before a silence counts as a drop.
const TRIES: u32 = 3;
/// Seconds allowed for one endpoint: two small packets and [`TRIES`] of each size, one second
/// each when not answered.
const SECONDS_PER_ENDPOINT: u64 = 8;

const FIX_PATH: &str = "the MTU of the switch ports on the path between the DPU and the tunnel \
                        endpoints named: the fabric must carry the site controller's MTU plus \
                        the 50 bytes VXLAN adds";
const FIX_SEGMENT: &str = "the MTU of the switch ports on those paths, when managed hosts are to \
                           use the MTU of their segment: their DPUs add 50 bytes to every packet \
                           and their traffic shares these switches. An endpoint may also refuse \
                           a large echo sent to itself while it forwards one";
const FIX_UPLINK: &str = "the MTU of the DPU's own uplinks, which `fabric.dpu.mtu` reads";
const FIX_SILENT: &str = "allow ICMP echo from the DPU's tunnel address to those tunnel \
                          endpoints, or accept that the fabric's MTU is not measured from that \
                          DPU";

pub(super) fn run(ctx: &Ctx) -> eyre::Result<Outcome> {
    let control_plane_dpu = !ctx.decided("dpu-in-the-site-controllers", "no DPU");
    // The site controller's link is in a VRF of its own, and its traffic tunnelled, with the SMN
    // on the control-plane DPU. Otherwise the DPU routes it in its default VRF.
    let vrf = match &ctx.sd.network.fnn {
        Some(fnn)
            if control_plane_dpu && frr::decided(ctx, "smn", "SMN on the control-plane DPU")? =>
        {
            Some(format!("vpc_{}", fnn.control_plane_vni))
        }
        _ => None,
    };
    check(ctx.sd, control_plane_dpu, vrf.as_deref(), &probe::shared())
}

/// The packet sizes: the site controller's MTU with the overhead, which the control plane
/// needs, and the largest MTU of a segment the control plane reaches (at most `pathMtu`) with
/// the overhead, when that is larger.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Sizes {
    control: u32,
    segment: Option<u32>,
}

fn sizes(sd: &SiteDef) -> Sizes {
    let n = &sd.network;
    let segments = &n.segments;
    let largest = std::iter::once(segments.admin.mtu)
        .chain(segments.managed_host_bmc.iter().map(|s| s.mtu))
        .chain(segments.host_inband.iter().map(|s| s.mtu))
        .max()
        .unwrap_or(0)
        .min(n.path_mtu);
    let control = n.site_controller_mtu_size + VXLAN_OVERHEAD;
    let segment = largest + VXLAN_OVERHEAD;
    Sizes {
        control,
        segment: (segment > control).then_some(segment),
    }
}

/// What the control plane must reach from one site controller: the name for the result, and
/// the address or prefix FRR is asked about.
#[derive(Debug, Clone, PartialEq)]
struct Destination {
    name: String,
    lookup: String,
}

/// The destinations of the site controller `own`: every other site controller, the gateway of
/// each segment the control plane reaches, the host `nico-pre` runs on when the site controller
/// names its address (`host`), and the default route. IPv4 only, as the tunnel addresses are.
fn destinations(sd: &SiteDef, own: &str, host: Option<IpAddr>) -> Vec<Destination> {
    let mut out = Vec::new();
    let mut add = |name: String, address: IpAddr| {
        if address.is_ipv4() {
            out.push(Destination {
                name,
                lookup: address.to_string(),
            });
        }
    };
    for c in derived_values::derive(sd, true).site_controllers {
        if let Some(address) = c.host_address.filter(|_| c.host_name != own) {
            add(format!("site controller {}", c.host_name), address);
        }
    }
    let segments = &sd.network.segments;
    add("admin".to_string(), segments.admin.gateway);
    for s in &segments.managed_host_bmc {
        add(format!("managedHostBmc {}", s.switch_name), s.gateway);
    }
    for s in &segments.host_inband {
        add(format!("hostInband {}", s.name), s.gateway);
    }
    if let Some(address) = host {
        add(own_host::NAME.to_string(), address);
    }
    out.push(Destination {
        name: "the default route".to_string(),
        lookup: "0.0.0.0/0".to_string(),
    });
    out
}

/// The tunnel endpoints of the route FRR printed for one lookup (`show ip route vrf <vrf>
/// <address> json`): the IPv4 next hops of the installed route that FRR marks `onLink`. That
/// mark is what a tunnel's next hop carries, the address of the far tunnel endpoint, which is
/// on no network of the interface. The interface differs: a route of the VRF's own VNI goes
/// out through its `vlan<n>_l3` interface, one imported from another through `vxlan<n>`.
/// `Err` says why there is none.
fn tunnel_endpoints(text: &str) -> Result<Vec<Ipv4Addr>, String> {
    let value: Value = serde_json::from_str(text.trim()).map_err(|_| {
        text.lines()
            .map(str::trim)
            .find(|l| !l.is_empty())
            .unwrap_or("no output")
            .to_string()
    })?;
    let flag = |r: &Value, key: &str| r.get(key).and_then(Value::as_bool) == Some(true);
    let route = value
        .as_object()
        .and_then(|entries| entries.values().next())
        .and_then(Value::as_array)
        .and_then(|list| {
            list.iter()
                .find(|r| flag(r, "installed"))
                .or_else(|| list.iter().find(|r| flag(r, "selected")))
        })
        .ok_or_else(|| "no route".to_string())?;
    let endpoints: Vec<Ipv4Addr> = route
        .get("nexthops")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|hop| flag(hop, "onLink"))
        .filter_map(|hop| hop.get("ip").and_then(Value::as_str)?.parse().ok())
        .collect();
    if endpoints.is_empty() {
        return Err("its route names no tunnel endpoint".to_string());
    }
    Ok(endpoints)
}

/// The command run in the HBN container: the DPU's tunnel address (the `local` of its VXLAN
/// interface), then for each endpoint whether a small packet is answered (two tries) and, when
/// it is, whether each size is ([`TRIES`] tries), the larger only after the smaller. A try that
/// is not answered waits a second, which is the pause before the next.
fn ping_command(sizes: Sizes, endpoints: &[Ipv4Addr]) -> String {
    let control = sizes.control - ECHO_HEADERS;
    let segment = sizes.segment.map_or(0, |s| s - ECHO_HEADERS);
    let endpoints = endpoints
        .iter()
        .map(Ipv4Addr::to_string)
        .collect::<Vec<_>>()
        .join(" ");
    format!(
        r#"sh -c 'l=$(ip -d link show type vxlan 2>/dev/null | grep -o "local [0-9.]*" | head -n 1 | cut -d" " -f2)
echo "local $l"
[ -n "$l" ] || exit 0
p() {{ n=0; while [ "$n" -lt "$3" ]; do o=$(ping -M do -s "$1" -c 1 -W 1 -I "$l" "$2" 2>&1); case "$o" in *"bytes from"*) echo ok; return;; *"local error"*) echo local; return;; esac; n=$((n+1)); done; echo no; }}
for t in {endpoints}; do
s=$(p 100 "$t" 2); a=-; b=-
if [ "$s" = ok ]; then a=$(p {control} "$t" {TRIES}); fi
if [ "$a" = ok ] && [ {segment} -gt 0 ]; then b=$(p {segment} "$t" {TRIES}); fi
echo "endpoint $t $s $a $b"
done'"#
    )
}

/// What the packets to an endpoint did.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Reply {
    /// Every size sent was answered.
    Carried,
    /// The control plane's size was answered and the segment's was not, in any try.
    SegmentDropped,
    /// The control plane's size was answered and the DPU could not send the segment's.
    SegmentTooLargeHere,
    /// A small packet was answered and the control plane's size was not, in any try.
    Dropped,
    /// The DPU could not send the control plane's size: its own uplink carries less.
    TooLargeHere,
    /// The endpoint does not answer a small packet.
    Silent,
}

/// What the ping command printed: the DPU's tunnel address and each endpoint's reply.
fn read_pings(text: &str) -> Result<(String, Vec<(Ipv4Addr, Reply)>), String> {
    let (mut local, mut replies) = (String::new(), Vec::new());
    for line in text.lines() {
        let words: Vec<&str> = line.split_whitespace().collect();
        match words.as_slice() {
            ["local", address] => local = address.to_string(),
            ["endpoint", address, small, control, segment] => {
                let Ok(address) = address.parse() else {
                    continue;
                };
                replies.push((
                    address,
                    match (*small, *control, *segment) {
                        ("ok", "ok", "no") => Reply::SegmentDropped,
                        ("ok", "ok", "local") => Reply::SegmentTooLargeHere,
                        ("ok", "ok", _) => Reply::Carried,
                        ("ok", "local", _) => Reply::TooLargeHere,
                        ("ok", _, _) => Reply::Dropped,
                        _ => Reply::Silent,
                    },
                ));
            }
            _ => {}
        }
    }
    if local.is_empty() {
        return Err("HBN has no VXLAN interface with an IPv4 local address".to_string());
    }
    Ok((local, replies))
}

/// A finding about one DPU: whether it blocks, what was seen, and what to do. One finding has
/// no semicolon: the report splits a result there.
struct Finding {
    blocks: bool,
    observed: String,
    fix: &'static str,
}

/// What one DPU showed: its tunnel address, each tunnel endpoint with what it serves and how it
/// replied, and the destinations that have no tunnel endpoint, with why.
struct Seen {
    local: String,
    endpoints: Vec<(Ipv4Addr, Vec<String>, Reply)>,
    untunnelled: Vec<String>,
}

/// The findings of one DPU, or the sentence for a pass.
fn judge(label: &str, seen: &Seen, sizes: Sizes) -> Result<String, Vec<Finding>> {
    let size = sizes.control;
    let answer = |n: usize| if n == 1 { "answers" } else { "answer" };
    let from = format!("{label} (from {})", seen.local);
    let count = |reply: Reply| {
        seen.endpoints
            .iter()
            .filter(|(_, _, r)| *r == reply)
            .count()
    };
    // The endpoints with one reply, those that serve the same destinations as one group:
    // `10.10.103.10, 10.10.103.11 (for admin, the default route)`.
    let named = |reply: Reply| -> Vec<String> {
        let mut groups: Vec<(Vec<String>, &Vec<String>)> = Vec::new();
        for (address, serves, _) in seen.endpoints.iter().filter(|(_, _, r)| *r == reply) {
            match groups.iter_mut().find(|(_, s)| *s == serves) {
                Some((addresses, _)) => addresses.push(address.to_string()),
                None => groups.push((vec![address.to_string()], serves)),
            }
        }
        groups
            .iter()
            .map(|(addresses, serves)| {
                format!("{} (for {})", addresses.join(", "), serves.join(", "))
            })
            .collect()
    };
    let (carried, silent) = (named(Reply::Carried), named(Reply::Silent));
    let mut findings = Vec::new();
    if !named(Reply::TooLargeHere).is_empty() {
        findings.push(Finding {
            blocks: true,
            observed: format!(
                "{from}: the DPU itself cannot send a packet of {size} bytes, its uplink \
                 carries less"
            ),
            fix: FIX_UPLINK,
        });
    }
    let dropped = named(Reply::Dropped);
    if !dropped.is_empty() {
        findings.push(Finding {
            blocks: true,
            observed: format!(
                "{from}: a packet of {size} bytes (`siteControllerMtuSize` plus \
                 {VXLAN_OVERHEAD}) is not answered in {TRIES} tries by {}, which {} a small one",
                dropped.join(", "),
                answer(count(Reply::Dropped))
            ),
            fix: FIX_PATH,
        });
    }
    // The larger size is a sample of the fabric for managed hosts: a warning.
    if let Some(segment) = sizes.segment {
        if !named(Reply::SegmentTooLargeHere).is_empty() {
            findings.push(Finding {
                blocks: false,
                observed: format!(
                    "{from}: the DPU itself cannot send a packet of {segment} bytes, its \
                     uplink carries less"
                ),
                fix: FIX_UPLINK,
            });
        }
        let dropped = named(Reply::SegmentDropped);
        if !dropped.is_empty() {
            findings.push(Finding {
                blocks: false,
                observed: format!(
                    "{from}: a packet of {segment} bytes (the largest segment MTU plus \
                     {VXLAN_OVERHEAD}) is not answered in {TRIES} tries by {}, which {} {size} \
                     bytes",
                    dropped.join(", "),
                    answer(count(Reply::SegmentDropped))
                ),
                fix: FIX_SEGMENT,
            });
        }
    }
    if findings.is_empty() && carried.is_empty() {
        let why = if seen.endpoints.is_empty() {
            "no destination of the control plane has a tunnel endpoint".to_string()
        } else {
            format!(
                "no tunnel endpoint answers a small packet ({})",
                silent.join(", ")
            )
        };
        findings.push(Finding {
            blocks: false,
            observed: format!("{from}: {why}, so the fabric's MTU was not measured"),
            fix: FIX_SILENT,
        });
    }
    if !findings.is_empty() {
        return Err(findings);
    }
    let carries = match sizes.segment {
        Some(segment) => format!("{size} and {segment} bytes"),
        None => format!("{size} bytes"),
    };
    let mut text = format!(
        "{from}: {carries} carried to {} tunnel endpoint{}: {}",
        count(Reply::Carried),
        if count(Reply::Carried) == 1 { "" } else { "s" },
        carried.join(", ")
    );
    let mut not_measured = silent
        .iter()
        .map(|s| format!("{s} did not answer ping"))
        .collect::<Vec<_>>();
    not_measured.extend(seen.untunnelled.iter().cloned());
    if !not_measured.is_empty() {
        text.push_str(&format!(", not measured: {}", not_measured.join(", ")));
    }
    Ok(text)
}

/// Asks one DPU: the route of each destination, then the pings to the tunnel endpoints found.
fn ask(
    runner: &Runner,
    dpu: &frr::Dpu,
    vrf: &str,
    wanted: &[Destination],
    sizes: Sizes,
) -> Result<Seen, String> {
    let lookups: Vec<(String, String)> = wanted
        .iter()
        .enumerate()
        .map(|(i, d)| {
            (
                format!("route:{i}"),
                format!("vtysh -c 'show ip route vrf {vrf} {} json'", d.lookup),
            )
        })
        .collect();
    let borrowed: Vec<(&str, &str)> = lookups
        .iter()
        .map(|(label, command)| (label.as_str(), command.as_str()))
        .collect();
    let routes = frr::read_hbn(runner, &dpu.target, &borrowed)?;
    let mut endpoints: Vec<(Ipv4Addr, Vec<String>, Reply)> = Vec::new();
    let mut untunnelled = Vec::new();
    for (d, (label, _)) in wanted.iter().zip(&lookups) {
        match tunnel_endpoints(routes.get(label).unwrap_or_default()) {
            Err(why) => untunnelled.push(format!("{} ({why})", d.name)),
            Ok(found) => {
                for address in found {
                    match endpoints.iter_mut().find(|(a, _, _)| *a == address) {
                        Some((_, serves, _)) => serves.push(d.name.clone()),
                        None => endpoints.push((address, vec![d.name.clone()], Reply::Silent)),
                    }
                }
            }
        }
    }
    let addresses: Vec<Ipv4Addr> = endpoints.iter().map(|(a, _, _)| *a).collect();
    // Every endpoint that does not answer costs its packets' wait.
    let patient = runner
        .clone()
        .with_timeout(runner.timeout().max(Duration::from_secs(
            30 + SECONDS_PER_ENDPOINT * addresses.len() as u64,
        )));
    let command = ping_command(sizes, &addresses);
    let pings = frr::read_hbn(&patient, &dpu.target, &[("pings", &command)])?;
    let (local, replies) = read_pings(pings.get("pings").unwrap_or_default())?;
    for (address, _, reply) in &mut endpoints {
        if let Some((_, r)) = replies.iter().find(|(a, _)| a == address) {
            *reply = *r;
        }
    }
    Ok(Seen {
        local,
        endpoints,
        untunnelled,
    })
}

fn check(
    sd: &SiteDef,
    control_plane_dpu: bool,
    vrf: Option<&str>,
    runner: &Runner,
) -> eyre::Result<Outcome> {
    if !control_plane_dpu {
        return Ok(Outcome::Skip(
            "no DPU: the site controllers have no control-plane DPU".to_string(),
        ));
    }
    let Some(vrf) = vrf else {
        return Ok(Outcome::Skip(
            "the control-plane DPUs route the site controllers' traffic in their default VRF, \
             without a tunnel (the `smn` decision is not SMN on the control-plane DPU)"
                .to_string(),
        ));
    };
    let dpus = frr::dpus(sd);
    if dpus.read.is_empty() {
        return Ok(Outcome::Skip(format!(
            "no site controller states dpuSsh{}",
            frr::deferred_note(&dpus.deferred)
        )));
    }
    let sizes = sizes(sd);
    let (mut findings, mut unread, mut held) = (Vec::new(), Vec::new(), Vec::new());
    for dpu in &dpus.read {
        let name = &dpu.controller.host_name;
        let label = format!("the DPU of {name}");
        // The DPU's site controller says where it sees the host `nico-pre` runs on. One that
        // does not is no finding about the fabric: that destination is not measured.
        let (host, unknown) = match own_host::seen_from(runner, &Target::Ssh(name.clone())) {
            Ok(Some(address)) => (Some(address), None),
            Ok(None) => (
                None,
                Some(format!(
                    "the session of site controller {name} names no address"
                )),
            ),
            Err(e) => (
                None,
                // One finding has no semicolon: the report splits a result there.
                Some(format!(
                    "site controller {name} could not be asked its address: {}",
                    e.replace("; ", ", ")
                )),
            ),
        };
        let wanted = destinations(sd, name, host);
        match ask(runner, dpu, vrf, &wanted, sizes) {
            Err(e) => unread.push(format!("{label}: {e}")),
            Ok(mut seen) => {
                seen.untunnelled
                    .extend(unknown.map(|why| format!("{} ({why})", own_host::NAME)));
                match judge(&label, &seen, sizes) {
                    Ok(text) => held.push(text),
                    Err(found) => findings.extend(found),
                }
            }
        }
    }
    let note = frr::deferred_note(&dpus.deferred);
    if findings.is_empty() {
        if !unread.is_empty() {
            return Err(eyre!(
                "could not ask the tunnel endpoints of {}",
                unread.join("; ")
            ));
        }
        return Ok(Outcome::Pass(format!("{}{note}", held.join("; "))));
    }
    findings.sort_by_key(|f| !f.blocks);
    let blocks = findings.iter().any(|f| f.blocks);
    let mut observed: Vec<String> = findings.iter().map(|f| f.observed.clone()).collect();
    // A DPU that could not be asked is said beside the findings, not left out.
    observed.extend(
        unread
            .iter()
            .map(|u| format!("could not ask the tunnel endpoints of {u}")),
    );
    let mut fixes: Vec<&str> = Vec::new();
    for f in &findings {
        if !fixes.contains(&f.fix) {
            fixes.push(f.fix);
        }
    }
    let (observed, fix) = (format!("{}{note}", observed.join("; ")), fixes.join("; "));
    Ok(if blocks {
        Outcome::Fail { observed, fix }
    } else {
        Outcome::Warn { observed, fix }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fixture::Example;

    const VRF: &str = "vpc_60020";

    /// The example with its site controllers at 1500 and its segments at 9000: the two sizes
    /// differ.
    fn two_sizes() -> Example {
        let example = Example::new();
        example.splice(
            "site-def.yaml",
            "siteControllerMtuSize: 9000",
            "siteControllerMtuSize: 1500",
        );
        example
    }

    /// A route as FRR prints it for a lookup: tunnel next hops `via`, each `address interface`.
    fn route(prefix: &str, via: &[(&str, &str)]) -> String {
        hops(prefix, via, true)
    }

    /// The same, with next hops that are tunnels (`on_link`) or not.
    fn hops(prefix: &str, via: &[(&str, &str)], on_link: bool) -> String {
        let hops: Vec<String> = via
            .iter()
            .map(|(ip, dev)| {
                format!(r#"{{"fib":true,"ip":"{ip}","interfaceName":"{dev}","vrf":"default","active":true,"onLink":{on_link},"weight":1}}"#)
            })
            .collect();
        format!(
            r#"{{"{prefix}":[{{"prefix":"{prefix}","protocol":"bgp","selected":true,"installed":true,"nexthops":[{}]}}]}}"#,
            hops.join(",")
        )
    }

    /// A route of the control-plane VRF's own VNI, as FRR on a control-plane DPU printed it for
    /// the address of another site controller (addresses changed): its next hop is the other
    /// DPU's tunnel address, through the VRF's `_l3` interface and not a `vxlan` one.
    const OWN_VNI: &str = r#"{"10.10.248.90/31":[{"protocol":"bgp","selected":true,"destSelected":true,"distance":20,"metric":0,"installed":true,"nexthopGroupId":5670,"uptime":"03w6d03h","prefix":"10.10.248.90/31","prefixLen":31,"vrfId":4,"vrfName":"vpc_60020","table":1002,"internalStatus":16,"internalFlags":8,"internalNextHopNum":1,"internalNextHopActiveNum":1,"installedNexthopGroupId":5670,"nexthops":[{"flags":267,"fib":true,"ip":"10.10.105.2","afi":"ipv4","interfaceIndex":7,"interfaceName":"vlan4030_l3","active":true,"onLink":true,"weight":1}]}
]}"#;

    /// The tunnel endpoints are the next hops FRR marks `onLink`, whatever the interface: a
    /// `vxlan` one for an imported route, the VRF's `_l3` one for a route of its own VNI. A
    /// next hop on a connected network, no route, and what is not JSON have none, and say why.
    #[test]
    fn the_tunnel_endpoints_of_a_route_are_read() {
        let both = route(
            "0.0.0.0/0",
            &[("10.10.103.10", "vxlan48"), ("10.10.103.11", "vxlan48")],
        );
        assert_eq!(
            tunnel_endpoints(&both).unwrap(),
            ["10.10.103.10", "10.10.103.11"].map(|a| a.parse::<Ipv4Addr>().unwrap())
        );
        assert_eq!(
            tunnel_endpoints(OWN_VNI).unwrap(),
            ["10.10.105.2".parse::<Ipv4Addr>().unwrap()]
        );
        let connected = hops("10.10.248.88/31", &[("10.10.248.89", "pf0hpf_if")], false);
        assert_eq!(
            tunnel_endpoints(&connected),
            Err("its route names no tunnel endpoint".to_string())
        );
        assert_eq!(tunnel_endpoints("{}"), Err("no route".to_string()));
        assert_eq!(
            tunnel_endpoints("% VRF vpc_60020 not found"),
            Err("% VRF vpc_60020 not found".to_string())
        );
    }

    /// The destinations of a site controller are the other two, the gateway of each segment
    /// the control plane reaches, the host `nico-pre` runs on when its address is known, and
    /// the default route. The site controllers' own out-of-band segment is not one. The command
    /// sends the size as `ping` counts it and tries it three times.
    #[test]
    fn the_destinations_and_the_command_come_from_the_site_definition() {
        Example::new().with_ctx(|ctx| {
            let names = |host: Option<&str>| -> Vec<String> {
                destinations(ctx.sd, "sc1", host.map(|a| a.parse().unwrap()))
                    .into_iter()
                    .map(|d| format!("{} {}", d.name, d.lookup))
                    .collect()
            };
            assert_eq!(
                names(Some("10.10.0.5")),
                [
                    "site controller sc2 10.10.248.91",
                    "site controller sc3 10.10.248.93",
                    "admin 10.10.60.1",
                    "managedHostBmc dc1-m01-ipmitor-01 10.10.250.1",
                    "managedHostBmc dc1-m02-ipmitor-01 10.10.250.129",
                    "hostInband rack1 10.10.72.1",
                    "the host nico-pre runs on 10.10.0.5",
                    "the default route 0.0.0.0/0",
                ]
            );
            // An address that is not known, or not IPv4, is no destination.
            assert_eq!(names(None).len(), 7);
            assert_eq!(names(Some("fd00::5")).len(), 7);
        });
        // With the site controllers at 1500 and a segment at 9000 two sizes are sent; with both
        // at 9000, as the example has them, one.
        two_sizes().with_ctx(|ctx| {
            assert_eq!(
                sizes(ctx.sd),
                Sizes {
                    control: 1550,
                    segment: Some(9050)
                }
            );
        });
        Example::new().with_ctx(|ctx| {
            let one = sizes(ctx.sd);
            assert_eq!(
                one,
                Sizes {
                    control: 9050,
                    segment: None
                }
            );
            assert!(ping_command(one, &[]).contains("[ 0 -gt 0 ]"));
        });
        let both = Sizes {
            control: 1550,
            segment: Some(9050),
        };
        let command = ping_command(both, &["10.10.103.10".parse().unwrap()]);
        assert!(command.contains("for t in 10.10.103.10; do"), "{command}");
        assert!(command.contains("a=$(p 1522 \"$t\" 3)"), "{command}");
        assert!(command.contains("b=$(p 9022 \"$t\" 3)"), "{command}");
        // The command goes inside single quotes on the DPU: it has none of its own.
        assert_eq!(command.matches('\'').count(), 2, "{command}");
    }

    /// What a DPU prints for the two reads: the route of each destination in the order asked
    /// (every destination through `via`, but those `routes` names by position), then the
    /// pings.
    fn printed(via: &str, routes: &[(usize, String)], local: &str, pings: &[&str]) -> String {
        let lookups: String = (0..12)
            .map(|i| {
                let text = routes
                    .iter()
                    .find(|(n, _)| *n == i)
                    .map(|(_, t)| t.clone())
                    .unwrap_or_else(|| route("10.0.0.0/8", &[(via, "vxlan48")]));
                format!("@@nico-pre:route:{i}@@\n{text}\n")
            })
            .collect();
        let pings: String = pings.iter().map(|p| format!("endpoint {p}\n")).collect();
        format!("{lookups}@@nico-pre:pings@@\nlocal {local}\n{pings}")
    }

    /// A stand-in `ssh`: each DPU prints what `by_address` gives for its address, and any other
    /// one endpoint that carries the size. Every site controller sees the host `nico-pre` runs
    /// on at 10.10.0.5.
    fn site(dir: &std::path::Path, by_address: &[(&str, String)]) -> Runner {
        site_seen_at(dir, by_address, "10.10.0.5")
    }

    /// The same, with what a site controller prints for the address of its session's client.
    fn site_seen_at(dir: &std::path::Path, by_address: &[(&str, String)], client: &str) -> Runner {
        let path = dir.join("ssh");
        let case = |pattern: &str, out: &str| {
            format!("{pattern}) cat <<'NICO_EOF'\n{out}\nNICO_EOF\n;;\n")
        };
        let cases: String = by_address
            .iter()
            .map(|(address, out)| case(&format!("*@{address}*"), out))
            .collect();
        let healthy = printed("10.10.102.9", &[], "10.10.105.9", &["10.10.102.9 ok ok -"]);
        probe::write_script(
            &path,
            &format!(
                "case \"$*\" in\n{}{cases}{}esac\nprintf '\\n@nico-pre-exit=0@\\n' >&2",
                case("*SSH_CONNECTION*", client),
                case("*", &healthy)
            ),
        );
        Runner::default().with_ssh_program(path)
    }

    /// Endpoints that carry the size pass, each named with what it serves, with an endpoint
    /// that does not answer `ping` and a destination with no tunnel listed as not measured. A
    /// size not answered fails with what the endpoint serves; a DPU that cannot send it is told
    /// apart; a DPU none of whose endpoints answers is a warning.
    #[test]
    fn each_tunnel_of_the_control_plane_is_asked() {
        Example::new().with_ctx(|ctx| {
            let dir = tempfile::tempdir().unwrap();
            // The first DPU reaches the second site controller through that DPU, the third
            // through an endpoint that does not answer ping, and has no route for the admin
            // segment; everything else goes through the gateway pair.
            let first = printed(
                "10.10.103.10",
                &[
                    (0, route("10.10.248.90/31", &[("10.10.105.2", "vxlan48")])),
                    (1, route("10.10.248.92/31", &[("10.10.105.3", "vxlan48")])),
                    (2, "{}".to_string()),
                ],
                "10.10.105.1",
                &[
                    "10.10.105.2 ok ok -",
                    "10.10.105.3 no - -",
                    "10.10.103.10 ok ok -",
                ],
            );
            let Outcome::Pass(text) = check(
                ctx.sd,
                true,
                Some(VRF),
                &site(dir.path(), &[("10.10.248.55", first)]),
            )
            .unwrap() else {
                panic!("not a pass")
            };
            let (sc1, rest) = text.split_once("; ").unwrap();
            assert!(
                sc1.starts_with(
                    "the DPU of sc1 (from 10.10.105.1): 9050 bytes carried to 2 tunnel \
                     endpoints: 10.10.105.2 (for site controller sc2), 10.10.103.10 (for \
                     managedHostBmc dc1-m01-ipmitor-01, "
                ),
                "{sc1}"
            );
            assert!(
                sc1.ends_with(
                    "the host nico-pre runs on, the default route), not measured: 10.10.105.3 \
                     (for site controller sc3) did not answer ping, admin (no route)"
                ),
                "{sc1}"
            );
            assert!(
                rest.starts_with(
                    "the DPU of sc2 (from 10.10.105.9): 9050 bytes carried to 1 tunnel \
                     endpoint: 10.10.102.9 (for site controller sc1, site controller sc3, admin"
                ),
                "{rest}"
            );

            let changed = [
                (
                    "10.10.248.55",
                    printed(
                        "10.10.102.1",
                        &[(0, route("10.10.248.90/31", &[("10.10.105.2", "vxlan48")]))],
                        "10.10.105.1",
                        &["10.10.105.2 ok no -", "10.10.102.1 ok ok -"],
                    ),
                ),
                (
                    "10.10.248.56",
                    printed(
                        "10.10.102.1",
                        &[],
                        "10.10.105.2",
                        &["10.10.102.1 ok local -"],
                    ),
                ),
                (
                    "10.10.248.57",
                    printed("10.10.102.1", &[], "10.10.105.3", &["10.10.102.1 no - -"]),
                ),
            ];
            let Outcome::Fail { observed, fix } =
                check(ctx.sd, true, Some(VRF), &site(dir.path(), &changed)).unwrap()
            else {
                panic!("not a failure")
            };
            let parts: Vec<&str> = observed.split("; ").collect();
            assert_eq!(parts.len(), 3, "{observed}");
            assert_eq!(
                parts[0],
                "the DPU of sc1 (from 10.10.105.1): a packet of 9050 bytes \
                 (`siteControllerMtuSize` plus 50) is not answered in 3 tries by 10.10.105.2 \
                 (for site controller sc2), which answers a small one"
            );
            assert_eq!(
                parts[1],
                "the DPU of sc2 (from 10.10.105.2): the DPU itself cannot send a packet of \
                 9050 bytes, its uplink carries less"
            );
            assert!(
                parts[2].starts_with(
                    "the DPU of sc3 (from 10.10.105.3): no tunnel endpoint answers a small \
                     packet (10.10.102.1 (for site controller sc1, "
                ) && parts[2].ends_with("so the fabric's MTU was not measured"),
                "{}",
                parts[2]
            );
            assert!(
                fix.starts_with("the MTU of the switch ports on the path between the DPU")
                    && fix.contains("`fabric.dpu.mtu`")
                    && fix.contains("allow ICMP echo"),
                "{fix}"
            );
        });
    }

    /// Endpoints that serve the same destinations are named as one group, and each endpoint
    /// counts.
    #[test]
    fn endpoints_that_serve_the_same_destinations_are_one_group() {
        Example::new().with_ctx(|ctx| {
            let dir = tempfile::tempdir().unwrap();
            // The admin segment and the default route both go through a pair of endpoints. A
            // site controller whose session names no address is said, and the default route is
            // then the seventh destination.
            let pair = route(
                "0.0.0.0/0",
                &[("10.10.103.10", "vxlan48"), ("10.10.103.11", "vxlan48")],
            );
            let pings = [
                "10.10.102.1 ok ok -",
                "10.10.103.10 ok ok -",
                "10.10.103.11 ok ok -",
            ];
            let first = printed(
                "10.10.102.1",
                &[(2, pair.clone()), (7, pair.clone())],
                "10.10.105.1",
                &pings,
            );
            let Outcome::Pass(text) = check(
                ctx.sd,
                true,
                Some(VRF),
                &site(dir.path(), &[("10.10.248.55", first)]),
            )
            .unwrap() else {
                panic!("not a pass")
            };
            assert!(
                text.contains("hostInband rack1, the host nico-pre runs on)"),
                "{text}"
            );
            let unnamed = printed(
                "10.10.102.1",
                &[(2, pair.clone()), (6, pair)],
                "10.10.105.1",
                &pings,
            );
            let Outcome::Pass(without) = check(
                ctx.sd,
                true,
                Some(VRF),
                &site_seen_at(dir.path(), &[("10.10.248.55", unnamed)], ""),
            )
            .unwrap() else {
                panic!("not a pass")
            };
            assert!(
                without.split("; ").next().unwrap().ends_with(
                    "10.10.103.10, 10.10.103.11 (for admin, the default route), not measured: \
                     the host nico-pre runs on (the session of site controller sc1 names no \
                     address)"
                ),
                "{without}"
            );
            let sc1 = text.split("; ").next().unwrap();
            assert!(
                sc1.starts_with(
                    "the DPU of sc1 (from 10.10.105.1): 9050 bytes carried to 3 tunnel \
                     endpoints: 10.10.102.1 (for site controller sc2, site controller sc3, "
                ),
                "{sc1}"
            );
            assert!(
                sc1.ends_with("10.10.103.10, 10.10.103.11 (for admin, the default route)"),
                "{sc1}"
            );
        });
    }

    /// With two sizes, an endpoint that carries the site controller's size and not the
    /// segment's is a warning that names both; one that carries both passes and the sentence
    /// names both sizes.
    #[test]
    fn the_segment_size_is_a_sample_and_only_warns() {
        two_sizes().with_ctx(|ctx| {
            let dir = tempfile::tempdir().unwrap();
            let Outcome::Pass(text) = check(
                ctx.sd,
                true,
                Some(VRF),
                &site(
                    dir.path(),
                    &[(
                        "10.10.248.55",
                        printed("10.10.102.1", &[], "10.10.105.1", &["10.10.102.1 ok ok ok"]),
                    )],
                ),
            )
            .unwrap() else {
                panic!("not a pass")
            };
            assert!(
                text.starts_with(
                    "the DPU of sc1 (from 10.10.105.1): 1550 and 9050 bytes carried to 1 tunnel \
                     endpoint: 10.10.102.1 (for "
                ),
                "{text}"
            );

            let changed = [
                (
                    "10.10.248.55",
                    printed("10.10.102.1", &[], "10.10.105.1", &["10.10.102.1 ok ok no"]),
                ),
                (
                    "10.10.248.56",
                    printed(
                        "10.10.102.1",
                        &[],
                        "10.10.105.2",
                        &["10.10.102.1 ok ok local"],
                    ),
                ),
            ];
            let Outcome::Warn { observed, fix } =
                check(ctx.sd, true, Some(VRF), &site(dir.path(), &changed)).unwrap()
            else {
                panic!("not a warning")
            };
            let (first, second) = observed.split_once("; ").unwrap();
            assert!(
                first.starts_with(
                    "the DPU of sc1 (from 10.10.105.1): a packet of 9050 bytes (the largest \
                     segment MTU plus 50) is not answered in 3 tries by 10.10.102.1 (for site \
                     controller sc2, "
                ) && first.ends_with("which answers 1550 bytes"),
                "{first}"
            );
            assert_eq!(
                second,
                "the DPU of sc2 (from 10.10.105.2): the DPU itself cannot send a packet of \
                 9050 bytes, its uplink carries less"
            );
            assert!(
                fix.starts_with("the MTU of the switch ports on those paths, when managed hosts"),
                "{fix}"
            );
        });
    }

    /// With no DPU, or with the site controllers' traffic in the default VRF, the check does
    /// not apply. A DPU that prints nothing, or whose HBN names no tunnel address, is an error
    /// alone, and is named beside a finding.
    #[test]
    fn what_cannot_be_asked_is_said() {
        Example::new().with_ctx(|ctx| {
            let dir = tempfile::tempdir().unwrap();
            let outcome = check(ctx.sd, false, Some(VRF), &site(dir.path(), &[])).unwrap();
            assert!(matches!(&outcome, Outcome::Skip(why) if why.starts_with("no DPU")));
            let outcome = check(ctx.sd, true, None, &site(dir.path(), &[])).unwrap();
            assert!(
                matches!(&outcome, Outcome::Skip(why) if why.contains("default VRF")),
                "{outcome:?}"
            );

            let no_address = [("10.10.248.55", printed("10.10.102.1", &[], "", &[]))];
            let err = check(ctx.sd, true, Some(VRF), &site(dir.path(), &no_address))
                .unwrap_err()
                .to_string();
            assert_eq!(
                err,
                "could not ask the tunnel endpoints of the DPU of sc1: HBN has no VXLAN \
                 interface with an IPv4 local address"
            );

            let both = [
                ("10.10.248.55", String::new()),
                (
                    "10.10.248.56",
                    printed("10.10.102.1", &[], "10.10.105.2", &["10.10.102.1 ok no -"]),
                ),
            ];
            let Outcome::Fail { observed, .. } =
                check(ctx.sd, true, Some(VRF), &site(dir.path(), &both)).unwrap()
            else {
                panic!("not a failure")
            };
            assert!(
                observed.contains("; could not ask the tunnel endpoints of the DPU of sc1: "),
                "{observed}"
            );
        });
    }
}
