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

//! `fabric.bmc-segments.routes`: each control-plane DPU has a route to every managed-host BMC
//! segment.
//!
//! The BMC and DPU OOB ports of the managed hosts sit in the `managedHostBmc` segments. NICo's
//! services answer them through the control plane, and the replies need a route there: with the
//! SMN on the control-plane DPU the datacenter exports the BMC networks with the managed-node BMC
//! route target and the DPU imports them into its control-plane VRF; otherwise the DPU learns
//! them from the ToR. Nothing has to be in the segment to read this: for each segment the check
//! asks FRR for the route to an address of it (`show ip route [vrf <vrf>] <address> json`, the
//! longest match, as the kernel would use it) on each DPU over `dpuSsh`.
//!
//! A route that covers the whole segment, an aggregate included, passes. A route that covers part
//! of it, or only the default route, is a warning: the traffic may still arrive, but not by the
//! route the datacenter was to advertise. No route at all is a failure.

use std::net::IpAddr;

use eyre::eyre;
use ipnet::IpNet;
use serde_json::Value;

use super::frr;
use super::return_path::probe_address;
use crate::harness::{Ctx, Outcome};
use crate::probe::{self, Runner};
use crate::sitedef::SiteDef;

pub(super) fn run(ctx: &Ctx) -> eyre::Result<Outcome> {
    let control_plane_dpu = !ctx.decided("dpu-in-the-site-controllers", "no DPU");
    // With the SMN on the DPU the managed hosts' BMC routes are imported into the control-plane
    // VRF, where the controller's traffic is routed; otherwise they are in the default VRF.
    let vrf = if frr::decided(ctx, "smn", "SMN on the control-plane DPU")? {
        ctx.sd
            .network
            .fnn
            .as_ref()
            .map(|f| format!("vpc_{}", f.control_plane_vni))
    } else {
        None
    };
    check(ctx.sd, control_plane_dpu, vrf.as_deref(), &probe::shared())
}

/// A managed-host BMC segment to look up: what the row calls it, its prefix, and an address of it
/// other than its gateway.
#[derive(Debug, Clone, PartialEq)]
struct Segment {
    name: String,
    prefix: IpNet,
    probe: IpAddr,
}

fn segments(sd: &SiteDef) -> Vec<Segment> {
    sd.network
        .segments
        .managed_host_bmc
        .iter()
        .filter_map(|s| {
            Some(Segment {
                name: format!("managedHostBmc {}", s.switch_name),
                prefix: s.prefix,
                probe: probe_address(&s.prefix, Some(s.gateway))?,
            })
        })
        .collect()
}

/// The route FRR selected for an address.
#[derive(Debug, Clone, PartialEq)]
struct Matched {
    prefix: IpNet,
    protocol: String,
    via: String,
}

/// `show ip route <address> json`: the route FRR matches, or `None` when it has none. The key is
/// the prefix that matched, and an empty list under it means nothing did. A reason FRR gave
/// instead of JSON (no such VRF) is the error, as its first line.
fn parse_route(text: &str) -> Result<Option<Matched>, String> {
    let first_line = || {
        text.lines()
            .find(|l| !l.trim().is_empty())
            .unwrap_or("no output")
            .trim()
            .to_string()
    };
    let value: Value = serde_json::from_str(text.trim()).map_err(|_| first_line())?;
    let Some((key, routes)) = value.as_object().and_then(|o| o.iter().next()) else {
        return Ok(None);
    };
    let Some(routes) = routes.as_array().filter(|r| !r.is_empty()) else {
        return Ok(None);
    };
    let route = routes
        .iter()
        .find(|r| r.get("selected").and_then(Value::as_bool) == Some(true))
        .unwrap_or(&routes[0]);
    let prefix: IpNet = key.parse().map_err(|_| first_line())?;
    let via = route
        .get("nexthops")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|n| {
            let ip = n.get("ip").and_then(Value::as_str)?;
            let dev = n.get("interfaceName").and_then(Value::as_str);
            Some(dev.map_or(ip.to_string(), |d| format!("{ip} on {d}")))
        })
        .collect::<Vec<_>>()
        .join(", ");
    Ok(Some(Matched {
        prefix,
        protocol: route
            .get("protocol")
            .and_then(Value::as_str)
            .unwrap_or("unknown")
            .to_string(),
        via,
    }))
}

/// What one DPU's table says about one segment.
#[derive(Debug, PartialEq)]
enum Finding {
    /// A route covers the whole segment.
    Routed(String),
    /// Only a route that covers part of the segment, or the default route.
    Weak(String),
    /// No route at all.
    None(String),
}

fn judge(segment: &Segment, matched: Option<&Matched>) -> Finding {
    let Some(m) = matched else {
        return Finding::None(format!(
            "no route to {} {} (not even a default route)",
            segment.name, segment.prefix
        ));
    };
    if m.prefix.prefix_len() == 0 {
        return Finding::Weak(format!(
            "{} {} is reached only through the default route ({} via {})",
            segment.name, segment.prefix, m.protocol, m.via
        ));
    }
    if m.prefix.contains(&segment.prefix) {
        Finding::Routed(format!("{} {}: {}", m.protocol, m.prefix, segment.name))
    } else {
        Finding::Weak(format!(
            "{} {} is covered only in part, by {} ({})",
            segment.name, segment.prefix, m.prefix, m.protocol
        ))
    }
}

/// The commands a DPU runs: one lookup per segment, in `vrf` when there is one.
fn commands(segments: &[Segment], vrf: Option<&str>) -> Vec<(String, String)> {
    segments
        .iter()
        .map(|s| {
            let family = if s.probe.is_ipv6() { "ipv6" } else { "ip" };
            let vrf = vrf.map_or(String::new(), |v| format!("vrf {v} "));
            (
                format!("route:{}", s.prefix),
                format!("vtysh -c 'show {family} route {vrf}{} json'", s.probe),
            )
        })
        .collect()
}

fn check(
    sd: &SiteDef,
    control_plane_dpu: bool,
    vrf: Option<&str>,
    runner: &Runner,
) -> eyre::Result<Outcome> {
    if !control_plane_dpu {
        return Ok(Outcome::Skip(
            "no DPU: the control-plane DPUs are what this check reads".to_string(),
        ));
    }
    if let Some(v) = vrf
        && !v
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "_-".contains(c))
    {
        return Err(eyre!("the VRF name `{v}` is not a name FRR takes"));
    }
    let segs = segments(sd);
    if segs.is_empty() {
        return Ok(Outcome::Skip(
            "no managedHostBmc segment is stated".to_string(),
        ));
    }
    let dpus = frr::dpus(sd);
    if dpus.read.is_empty() {
        return Ok(Outcome::Skip(format!(
            "no site controller states dpuSsh{}",
            frr::deferred_note(&dpus.deferred)
        )));
    }
    let owned = commands(&segs, vrf);
    let cmds: Vec<(&str, &str)> = owned
        .iter()
        .map(|(l, c)| (l.as_str(), c.as_str()))
        .collect();
    let (mut fails, mut warns, mut unreached, mut held) =
        (Vec::new(), Vec::new(), Vec::new(), Vec::new());
    for dpu in &dpus.read {
        let sc = dpu.controller;
        let sections = match frr::read_hbn(runner, &dpu.target, &cmds) {
            Ok(s) => s,
            Err(e) => {
                unreached.push(format!("the DPU of {}: {e}", sc.host_name));
                continue;
            }
        };
        let (mut routed, mut protocols) = (0, Vec::<String>::new());
        for seg in &segs {
            let label = format!("route:{}", seg.prefix);
            let found = match parse_route(sections.get(&label).unwrap_or_default()) {
                Ok(m) => m,
                Err(e) => {
                    unreached.push(format!("the DPU of {}: {e}", sc.host_name));
                    continue;
                }
            };
            match judge(seg, found.as_ref()) {
                Finding::Routed(_) => {
                    routed += 1;
                    if let Some(m) = &found
                        && !protocols.contains(&m.protocol)
                    {
                        protocols.push(m.protocol.clone());
                    }
                }
                Finding::Weak(w) => warns.push(format!("the DPU of {}: {w}", sc.host_name)),
                Finding::None(w) => fails.push(format!("the DPU of {}: {w}", sc.host_name)),
            }
        }
        if routed > 0 {
            held.push(format!(
                "{}: {routed} BMC segment prefixes routed ({})",
                sc.host_name,
                protocols.join(", ")
            ));
        }
    }
    let note = frr::deferred_note(&dpus.deferred);
    let where_ = vrf.map_or(String::new(), |v| format!(" in VRF {v}"));
    if !fails.is_empty() {
        return Ok(Outcome::Fail {
            observed: format!("{}{where_}{note}", fails.join("; ")),
            fix: "the datacenter's export of the managed-node BMC networks (route target 900 with \
                  the SMN on the DPU) and the DPU's import of it, or the ToR's advertisement of \
                  the prefix"
                .to_string(),
        });
    }
    if !unreached.is_empty() {
        return Err(eyre!(
            "could not read the BMC segment routes of {}",
            unreached.join("; ")
        ));
    }
    if !warns.is_empty() {
        return Ok(Outcome::Warn {
            observed: format!("{}{where_}{note}", warns.join("; ")),
            fix: "advertise the BMC segment prefixes to the DPU (route target 900 with the SMN on \
                  the DPU), so the replies do not depend on a default route or an aggregate that \
                  does not cover the segment"
                .to_string(),
        });
    }
    Ok(Outcome::Pass(format!("{}{where_}{note}", held.join("; "))))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::checklists::fabric::frr::fixture_section;
    use crate::fixture::Example;

    /// What FRR 9.1 printed for an address under a /24 static route, for one only the default
    /// route covers, for one nothing covers, and for a VRF it does not have (captured in a
    /// container).
    const REAL: &str = include_str!("fixtures/frr-prefix-route-linux.txt");

    fn real(heading: &str) -> String {
        fixture_section(REAL, heading)
    }

    fn segment(prefix: &str, probe: &str) -> Segment {
        Segment {
            name: "managedHostBmc dc1-m01-ipmitor-01".to_string(),
            prefix: prefix.parse().unwrap(),
            probe: probe.parse().unwrap(),
        }
    }

    /// Real FRR output read: the route that matched with its protocol and next hop, the default
    /// route when only it covers, nothing when the list is empty, and the reason when FRR gave
    /// no JSON.
    #[test]
    fn real_frr_output_is_read_as_the_matching_route() {
        let agg = parse_route(&real("show ip route 10.10.250.2 json")).unwrap();
        assert_eq!(
            agg,
            Some(Matched {
                prefix: "10.10.250.0/24".parse().unwrap(),
                protocol: "static".to_string(),
                via: "172.17.0.1 on eth0".to_string(),
            })
        );
        let default = parse_route(&real(
            "show ip route 10.10.251.2 json: an address only the default",
        ))
        .unwrap()
        .unwrap();
        assert_eq!(
            (default.prefix, default.protocol.as_str()),
            ("0.0.0.0/0".parse().unwrap(), "kernel")
        );
        assert_eq!(
            parse_route(&real("show ip route 10.10.251.2 json: an address nothing")).unwrap(),
            None
        );
        assert_eq!(
            parse_route(&real("show ip route vrf vpc_60020")).unwrap_err(),
            "% VRF vpc_60020 not found"
        );
        assert_eq!(parse_route("{}").unwrap(), None);
    }

    /// A route that covers the segment, an aggregate included, passes; the default route alone,
    /// or a route that covers part of the segment, is weak and named; no route fails.
    #[test]
    fn a_segment_is_judged_by_the_route_that_covers_it() {
        let seg = segment("10.10.250.0/25", "10.10.250.2");
        let m = |p: &str, proto: &str| Matched {
            prefix: p.parse().unwrap(),
            protocol: proto.to_string(),
            via: "169.254.0.1".to_string(),
        };
        assert!(matches!(
            judge(&seg, Some(&m("10.10.250.0/25", "bgp"))),
            Finding::Routed(_)
        ));
        assert!(matches!(
            judge(&seg, Some(&m("10.10.250.0/24", "bgp"))),
            Finding::Routed(_)
        ));
        let Finding::Weak(w) = judge(&seg, Some(&m("0.0.0.0/0", "bgp"))) else {
            panic!("default")
        };
        assert!(w.contains("only through the default route"), "{w}");
        let Finding::Weak(w) = judge(&seg, Some(&m("10.10.250.0/26", "bgp"))) else {
            panic!("part")
        };
        assert!(w.contains("covered only in part, by 10.10.250.0/26"), "{w}");
        let Finding::None(w) = judge(&seg, None) else {
            panic!("none")
        };
        assert!(
            w.contains("no route to managedHostBmc dc1-m01-ipmitor-01 10.10.250.0/25"),
            "{w}"
        );
    }

    /// One lookup per segment at an address that is not the gateway, in the control-plane VRF
    /// when the SMN is on the DPU.
    #[test]
    fn the_lookups_are_made_in_the_vrf_at_a_non_gateway_address() {
        let example = Example::new();
        example.with_ctx(|ctx| {
            let segs = segments(ctx.sd);
            assert_eq!(
                segs.iter().map(|s| s.probe.to_string()).collect::<Vec<_>>(),
                ["10.10.250.2", "10.10.250.130"]
            );
            let cmds = commands(&segs, Some("vpc_60020"));
            assert_eq!(cmds[0].0, "route:10.10.250.0/25");
            assert_eq!(
                cmds[0].1,
                "vtysh -c 'show ip route vrf vpc_60020 10.10.250.2 json'"
            );
            assert_eq!(
                commands(&segs, None)[1].1,
                "vtysh -c 'show ip route 10.10.250.130 json'"
            );
        });
    }

    /// A stand-in `ssh`: each DPU prints, for the two segments of the example, the JSON given.
    fn site(dir: &std::path::Path, first: &str, second: &str) -> Runner {
        let path = dir.join("ssh");
        probe::write_script(
            &path,
            &format!(
                "echo '@@nico-pre:route:10.10.250.0/25@@'\ncat <<'NICO_EOF'\n{first}\nNICO_EOF\necho '@@nico-pre:route:10.10.250.128/25@@'\ncat <<'NICO_EOF'\n{second}\nNICO_EOF\nprintf '\\n@nico-pre-exit=0@\\n' >&2"
            ),
        );
        Runner::default().with_ssh_program(path)
    }

    /// The whole check over the example: routes that cover both segments pass in the control-plane
    /// VRF; the default route alone is a warning naming the segment; no route at all fails; a
    /// VRF the DPU does not have is an error carrying FRR's words.
    #[test]
    fn the_check_reads_every_dpu_for_every_segment() {
        let example = Example::new();
        example.with_ctx(|ctx| {
            let dir = tempfile::tempdir().unwrap();
            let agg = real("show ip route 10.10.250.2 json");
            let default = real("show ip route 10.10.251.2 json: an address only the default");
            let none = real("show ip route 10.10.251.2 json: an address nothing");
            let vrf = Some("vpc_60020");

            let outcome = check(ctx.sd, true, vrf, &site(dir.path(), &agg, &agg)).unwrap();
            assert_eq!(
                outcome,
                Outcome::Pass(
                    "sc1: 2 BMC segment prefixes routed (static); \
                     sc2: 2 BMC segment prefixes routed (static); \
                     sc3: 2 BMC segment prefixes routed (static) in VRF vpc_60020"
                        .to_string()
                )
            );

            let outcome = check(ctx.sd, true, vrf, &site(dir.path(), &agg, &default)).unwrap();
            let Outcome::Warn { observed, .. } = &outcome else {
                panic!("{outcome:?}")
            };
            assert!(
                observed.contains("the DPU of sc1: managedHostBmc dc1-m02-ipmitor-01 10.10.250.128/25 is reached only through the default route"),
                "{observed}"
            );

            let outcome = check(ctx.sd, true, vrf, &site(dir.path(), &none, &agg)).unwrap();
            let Outcome::Fail { observed, .. } = &outcome else {
                panic!("{outcome:?}")
            };
            assert!(
                observed.contains("no route to managedHostBmc dc1-m01-ipmitor-01 10.10.250.0/25")
                    && observed.ends_with("in VRF vpc_60020"),
                "{observed}"
            );

            let missing = real("show ip route vrf vpc_60020");
            let err = check(ctx.sd, true, vrf, &site(dir.path(), &missing, &missing))
                .unwrap_err()
                .to_string();
            assert!(err.contains("the DPU of sc1: % VRF vpc_60020 not found"), "{err}");

            let outcome = probe::with_test_runner(site(dir.path(), &agg, &agg), || {
                run(ctx).unwrap()
            });
            assert!(matches!(outcome, Outcome::Pass(_)), "{outcome:?}");
        });
    }

    /// With no DPU, no segment, or no `dpuSsh` the check skips; a VRF name FRR would not take is
    /// refused before anything is sent.
    #[test]
    fn nothing_to_read_is_a_skip() {
        let example = Example::new();
        example.with_ctx(|ctx| {
            assert!(matches!(
                check(ctx.sd, false, None, &Runner::default()).unwrap(),
                Outcome::Skip(w) if w.contains("no DPU")
            ));
            let err = check(ctx.sd, true, Some("vpc; reboot"), &Runner::default())
                .unwrap_err()
                .to_string();
            assert!(err.contains("not a name FRR takes"), "{err}");
        });
        let example = Example::new();
        for ip in [55, 56, 57] {
            example.splice(
                "site-def.yaml",
                &format!("dpuSsh: {{ address: 10.10.248.{ip}, user: ubuntu }},"),
                "",
            );
        }
        example.with_ctx(|ctx| {
            assert!(matches!(
                check(ctx.sd, true, None, &Runner::default()).unwrap(),
                Outcome::Skip(w) if w.contains("no site controller states dpuSsh")
            ));
        });
    }
}
