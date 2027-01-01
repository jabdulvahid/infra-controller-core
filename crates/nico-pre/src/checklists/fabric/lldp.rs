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

//! `fabric.uplinks.lldp`: each site controller's uplinks are up and see the ToR the cabling plan
//! names.
//!
//! Read in the OS of the control-plane DPU over `dpuSsh` (the controller itself over SSH to its
//! `hostName` with no DPU): `lldpcli show neighbors -f json0` and `ip -j link show dev <port>` for
//! each uplink. `json0` is the form with one shape: `-f json` prints `interface` as an object
//! when one interface has a neighbour and as a list when several do. The port names are the
//! ones `siteControllers[].uplinks` lists, and `p0` and `p1` for a DPU whose list is absent.
//!
//! A control-plane DPU as its install scripts build it runs no LLDP daemon, so `lldpcli` is not
//! there. Where `lldpcli` gives no answer the ToR's own announcement is read off the wire: one
//! received LLDP frame per uplink, captured with `tcpdump` and printed as hex, which this module
//! decodes (the hex form does not depend on how a `tcpdump` version words its decoding). A switch
//! announces itself every 30 seconds unless it is set otherwise, so the capture waits
//! [`CAPTURE_SECONDS`].

use std::time::Duration;

use eyre::eyre;
use serde_json::Value;

use super::frr::{self, Sections};
use crate::harness::{Ctx, Outcome};
use crate::probe::{self, Runner, Target};
use crate::sitedef::{SiteController, SiteDef};

pub(super) fn run(ctx: &Ctx) -> eyre::Result<Outcome> {
    let control_plane_dpu = !ctx.decided("dpu-in-the-site-controllers", "no DPU");
    check(ctx.sd, control_plane_dpu, &probe::shared())
}

/// An uplink to read: the local port and, when the site definition states them, the ToR's LLDP
/// system name and its port.
#[derive(Debug, Clone, PartialEq)]
struct Port {
    name: String,
    tor: Option<String>,
    tor_port: Option<String>,
}

/// The uplinks of `sc` and whether the site definition states them. A DPU has p0 and p1 whether
/// or not they are stated; a host's port names are not known, so without them it has none.
fn ports(sc: &SiteController, control_plane_dpu: bool) -> eyre::Result<Option<(Vec<Port>, bool)>> {
    match &sc.uplinks {
        Some(list) if !list.is_empty() => {
            let mut out = Vec::new();
            for u in list {
                // The name reaches a shell: only an interface name does.
                if u.port.is_empty()
                    || !u
                        .port
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || "_.:-".contains(c))
                {
                    return Err(eyre!(
                        "{}: the uplink port `{}` is not an interface name",
                        sc.host_name,
                        u.port
                    ));
                }
                out.push(Port {
                    name: u.port.clone(),
                    tor: Some(u.tor.clone()),
                    tor_port: u.tor_port.clone(),
                });
            }
            Ok(Some((out, true)))
        }
        _ if control_plane_dpu => Ok(Some((
            ["p0", "p1"]
                .iter()
                .map(|p| Port {
                    name: (*p).to_string(),
                    tor: None,
                    tor_port: None,
                })
                .collect(),
            false,
        ))),
        _ => Ok(None),
    }
}

/// An LLDP neighbour of one of the machine's interfaces.
#[derive(Debug, Clone, PartialEq)]
struct Neighbour {
    interface: String,
    /// The neighbour's LLDP system name.
    system: Option<String>,
    port_id: Option<String>,
    port_descr: Option<String>,
}

/// The reason in what a command printed when it failed: its first line, passing over the warning
/// `sudo` prints on a machine that cannot resolve its own hostname, and the notice `tcpdump`
/// prints before it starts.
fn reason(text: &str) -> String {
    text.lines()
        .map(str::trim)
        .find(|l| {
            !l.is_empty()
                && !l.starts_with("sudo: unable to resolve host")
                && !l.starts_with("tcpdump: verbose output suppressed")
        })
        .unwrap_or("no output")
        .to_string()
}

/// `lldpcli show neighbors -f json0`. An error is the first line of what was not JSON (a refused
/// `sudo`, no `lldpcli`, no daemon).
fn parse_neighbours(text: &str) -> Result<Vec<Neighbour>, String> {
    let value: Value = serde_json::from_str(text.trim()).map_err(|_| reason(text))?;
    let first = |v: Option<&Value>, key: &str| -> Option<String> {
        v?.get(0)?
            .get(key)?
            .get(0)?
            .get("value")?
            .as_str()
            .map(str::to_string)
    };
    Ok(value
        .pointer("/lldp/0/interface")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|i| {
            Some(Neighbour {
                interface: i.get("name")?.as_str()?.to_string(),
                system: first(i.get("chassis"), "name"),
                port_id: first(i.get("port"), "id"),
                port_descr: first(i.get("port"), "descr"),
            })
        })
        .collect())
}

/// How long a capture waits for the ToR's announcement on an uplink, in seconds.
const CAPTURE_SECONDS: u64 = 70;

/// The bytes of the frame `tcpdump -xx` printed: its hex lines (`0x0010:  048a 63c4 ...`), each
/// word one or two bytes.
fn frame_bytes(text: &str) -> Option<Vec<u8>> {
    let mut bytes = Vec::new();
    for line in text.lines() {
        let Some((offset, hex)) = line.trim_start().split_once(':') else {
            continue;
        };
        if !offset.starts_with("0x") {
            continue;
        }
        for word in hex.split_whitespace() {
            for i in (0..word.len()).step_by(2) {
                bytes.push(u8::from_str_radix(word.get(i..i + 2)?, 16).ok()?);
            }
        }
    }
    (!bytes.is_empty()).then_some(bytes)
}

/// The text of a TLV's value, or nothing when it is empty.
fn tlv_text(value: &[u8]) -> Option<String> {
    let text = String::from_utf8_lossy(value);
    let text = text.trim_matches('\0').trim();
    (!text.is_empty()).then(|| text.to_string())
}

/// A port id as `lldpcli` prints it: a MAC address in colon form, and any other subtype (an
/// interface name, an alias, a locally assigned name) as its text.
fn port_id_text(value: &[u8]) -> Option<String> {
    let (subtype, id) = value.split_first()?;
    if *subtype == 3 && id.len() == 6 {
        return Some(
            id.iter()
                .map(|b| format!("{b:02x}"))
                .collect::<Vec<_>>()
                .join(":"),
        );
    }
    tlv_text(id)
}

/// The neighbour an LLDP frame announces: its system name (TLV 5), port id (TLV 2) and port
/// description (TLV 4). Nothing when the bytes are not an LLDP frame.
fn decode_frame(interface: &str, frame: &[u8]) -> Option<Neighbour> {
    // The Ethernet header is two addresses and the type, after a VLAN tag when there is one.
    let mut at = 12;
    if frame.get(at..at + 2)? == [0x81, 0x00] {
        at += 4;
    }
    if frame.get(at..at + 2)? != [0x88, 0xcc] {
        return None;
    }
    at += 2;
    let mut neighbour = Neighbour {
        interface: interface.to_string(),
        system: None,
        port_id: None,
        port_descr: None,
    };
    // Each TLV starts with seven bits of type and nine of length. A frame cut short ends the
    // reading with what came before.
    while let Some(head) = frame.get(at..at + 2) {
        let kind = head[0] >> 1;
        let len = (usize::from(head[0] & 1) << 8) | usize::from(head[1]);
        let Some(value) = frame.get(at + 2..at + 2 + len) else {
            break;
        };
        at += 2 + len;
        match kind {
            0 => break,
            2 => neighbour.port_id = port_id_text(value),
            4 => neighbour.port_descr = tlv_text(value),
            5 => neighbour.system = tlv_text(value),
            _ => {}
        }
    }
    Some(neighbour)
}

/// What the capture on one uplink gave: the neighbour a frame announces, nothing when `tcpdump`
/// listened for the whole wait and no frame came, or the reason it could not listen.
fn parse_capture(interface: &str, out: &str, err: &str) -> Result<Option<Neighbour>, String> {
    if let Some(bytes) = frame_bytes(out) {
        return decode_frame(interface, &bytes)
            .map(Some)
            .ok_or_else(|| "the frame captured is not an LLDP frame".to_string());
    }
    if err.contains("listening on") {
        return Ok(None);
    }
    Err(reason(err))
}

/// The neighbours when `lldpcli` gave none (`why`): those of the frames captured on the uplinks.
/// With no capture in the output, or one that could not run, the read failed, and both reasons are
/// said unless they are the same one (a refused `sudo`).
fn captured(ports: &[Port], s: &Sections, why: String) -> Result<Vec<Neighbour>, String> {
    let mut neighbours = Vec::new();
    for p in ports {
        let Some(out) = s.get(&format!("capture:{}", p.name)) else {
            return Err(why);
        };
        let err = s
            .get(&format!("capture-err:{}", p.name))
            .unwrap_or_default();
        match parse_capture(&p.name, out, err) {
            Ok(found) => neighbours.extend(found),
            Err(e) if e == why => return Err(why),
            Err(e) => {
                return Err(format!(
                    "no LLDP daemon answered ({why}) and the capture on {} failed ({e})",
                    p.name
                ));
            }
        }
    }
    Ok(neighbours)
}

/// What `ip -j link show dev <port>` said of an uplink.
#[derive(Debug, PartialEq)]
enum Link {
    Up,
    /// Its operational state, as iproute2 prints it.
    Down(String),
    /// The reason `ip` gave: no such device, no `ip`.
    Missing(String),
}

fn parse_link(text: &str) -> Link {
    let state = serde_json::from_str::<Value>(text.trim())
        .ok()
        .and_then(|v| v.get(0)?.get("operstate")?.as_str().map(str::to_string));
    match state {
        // A device that reports no state of its own (a virtual one) is up when it is not down.
        Some(s) if s == "UP" || s == "UNKNOWN" => Link::Up,
        Some(s) => Link::Down(s),
        None => Link::Missing(
            text.lines()
                .find(|l| !l.trim().is_empty())
                .unwrap_or("no output")
                .trim()
                .to_string(),
        ),
    }
}

/// The names agree ignoring case and a domain suffix on either (`dc1-tor-01` is
/// `dc1-tor-01.example.net`).
fn same_system(a: &str, b: &str) -> bool {
    let (a, b) = (a.to_ascii_lowercase(), b.to_ascii_lowercase());
    a == b
        || a.strip_prefix(&b).is_some_and(|r| r.starts_with('.'))
        || b.strip_prefix(&a).is_some_and(|r| r.starts_with('.'))
}

/// The script a machine runs, for `ports`.
fn script(ports: &[Port]) -> String {
    // The JSON is the stdout alone: `sudo`'s hostname warning is on stderr and must not precede
    // it. When the command fails, its stderr (a refused `sudo`, no `lldpcli`) is the section.
    let mut s = String::from(
        "e=$(mktemp)\n\
         echo '@@nico-pre:lldp@@'\n\
         out=$(sudo lldpcli show neighbors -f json0 2>\"$e\"); st=$?\n\
         if [ \"$st\" = 0 ]; then printf '%s\\n' \"$out\"; else cat \"$e\"; printf '%s\\n' \"$out\"; fi\n\
         rm -f \"$e\"\n",
    );
    for p in ports {
        s.push_str(&format!(
            "echo '@@nico-pre:link:{0}@@'\nip -j link show dev {0} 2>&1\n",
            p.name
        ));
    }
    // With no answer from `lldpcli`, one received LLDP frame per uplink, all uplinks at once:
    // `-Q in` leaves out the frames the machine's own port sends, `-xx` prints the frame as hex.
    let names = ports
        .iter()
        .map(|p| p.name.as_str())
        .collect::<Vec<_>>()
        .join(" ");
    s.push_str(&format!(
        "if [ \"$st\" != 0 ]; then\n\
         d=$(mktemp -d)\n\
         for p in {names}; do\n\
         sudo timeout {CAPTURE_SECONDS} tcpdump -i \"$p\" -Q in -c 1 -xx ether proto 0x88cc >\"$d/$p.out\" 2>\"$d/$p.err\" &\n\
         done\n\
         wait\n\
         for p in {names}; do\n\
         echo \"@@nico-pre:capture:$p@@\"; cat \"$d/$p.out\"\n\
         echo \"@@nico-pre:capture-err:$p@@\"; cat \"$d/$p.err\"\n\
         done\n\
         rm -rf \"$d\"\n\
         fi\n"
    ));
    s
}

/// What is wrong with one machine's uplinks, or what held: each uplink's link is up, has a
/// neighbour, and the neighbour is the ToR and port the site definition names.
fn judge(
    ports: &[Port],
    neighbours: &[Neighbour],
    links: &[(String, Link)],
) -> Result<String, Vec<String>> {
    let mut problems = Vec::new();
    let mut held = Vec::new();
    for p in ports {
        match links.iter().find(|(n, _)| n == &p.name).map(|(_, l)| l) {
            Some(Link::Up) => {}
            Some(Link::Down(state)) => {
                problems.push(format!("{}: the link is {state}", p.name));
                continue;
            }
            Some(Link::Missing(why)) => {
                problems.push(format!("{}: {why}", p.name));
                continue;
            }
            None => {
                problems.push(format!("{}: its link state was not read", p.name));
                continue;
            }
        }
        let seen: Vec<&Neighbour> = neighbours
            .iter()
            .filter(|n| n.interface == p.name)
            .collect();
        if seen.is_empty() {
            problems.push(format!(
                "{}: the link is up but LLDP shows no neighbour",
                p.name
            ));
            continue;
        }
        let describe = |n: &Neighbour| {
            format!(
                "{}{}",
                n.system.as_deref().unwrap_or("an unnamed switch"),
                n.port_id
                    .as_deref()
                    .map_or(String::new(), |id| format!(" {id}"))
            )
        };
        let tor_ok = |n: &Neighbour| match (&p.tor, &n.system) {
            (Some(want), Some(got)) => same_system(want, got),
            (Some(_), None) => false,
            (None, _) => true,
        };
        let port_ok = |n: &Neighbour| match &p.tor_port {
            Some(want) => [&n.port_id, &n.port_descr]
                .iter()
                .any(|v| v.as_deref().is_some_and(|v| v.eq_ignore_ascii_case(want))),
            None => true,
        };
        let on_tor: Vec<&Neighbour> = seen.iter().copied().filter(|n| tor_ok(n)).collect();
        let Some(first) = on_tor.first() else {
            problems.push(format!(
                "{}: the neighbour is {}, the site definition says {}",
                p.name,
                seen.iter()
                    .map(|n| describe(n))
                    .collect::<Vec<_>>()
                    .join(", "),
                p.tor.as_deref().unwrap_or_default()
            ));
            continue;
        };
        let Some(on_port) = on_tor.iter().copied().find(|n| port_ok(n)) else {
            problems.push(format!(
                "{}: the neighbour's port is {}, the site definition says {}",
                p.name,
                first.port_id.as_deref().unwrap_or("not given"),
                p.tor_port.as_deref().unwrap_or_default()
            ));
            continue;
        };
        held.push(format!("{} -> {}", p.name, describe(on_port)));
    }
    if problems.is_empty() {
        Ok(held.join(", "))
    } else {
        Err(problems)
    }
}

fn check(sd: &SiteDef, control_plane_dpu: bool, runner: &Runner) -> eyre::Result<Outcome> {
    let (mut fails, mut warns, mut unreached, mut held, mut deferred) =
        (Vec::new(), Vec::new(), Vec::new(), Vec::new(), Vec::new());
    for sc in &sd.hosts.site_controllers {
        let target = if control_plane_dpu {
            match frr::ssh_target(sc) {
                Some(t) => t,
                None => {
                    deferred.push(format!("the DPU of {} (no dpuSsh)", sc.host_name));
                    continue;
                }
            }
        } else {
            Target::Ssh(sc.host_name.clone())
        };
        let Some((ports, stated)) = ports(sc, control_plane_dpu)? else {
            deferred.push(format!(
                "the uplinks of {} (not stated, and the host's port names are not known)",
                sc.host_name
            ));
            continue;
        };
        // A capture waits for the ToR's next announcement: the run may take that long.
        let runner = runner.clone().with_timeout(
            runner
                .timeout()
                .max(Duration::from_secs(CAPTURE_SECONDS + 30)),
        );
        let read = frr::read(&runner, &target, &script(&ports)).and_then(|s: Sections| {
            let neighbours = parse_neighbours(s.get("lldp").unwrap_or_default())
                .or_else(|why| captured(&ports, &s, why))?;
            let links = ports
                .iter()
                .map(|p| {
                    (
                        p.name.clone(),
                        parse_link(s.get(&format!("link:{}", p.name)).unwrap_or_default()),
                    )
                })
                .collect::<Vec<_>>();
            Ok((neighbours, links))
        });
        match read {
            Err(e) => unreached.push(format!("{}: {e}", sc.host_name)),
            Ok((neighbours, links)) => match judge(&ports, &neighbours, &links) {
                Ok(text) => {
                    held.push(format!("{}: {text}", sc.host_name));
                    if !stated {
                        warns.push(format!(
                            "{}: `uplinks` is not stated, so the neighbours were counted, not compared with the cabling plan",
                            sc.host_name
                        ));
                    } else if ports.len() == 1 {
                        warns.push(format!(
                            "{}: one uplink only ({}): no path survives its loss",
                            sc.host_name, ports[0].name
                        ));
                    }
                }
                Err(p) => fails.push(format!("{}: {}", sc.host_name, p.join("; "))),
            },
        }
    }
    let note = frr::deferred_note(&deferred);
    if !fails.is_empty() {
        return Ok(Outcome::Fail {
            observed: format!("{}{note}", fails.join("; ")),
            fix: "the cabling, or LLDP on the ToR port, or the uplinks the site definition lists"
                .to_string(),
        });
    }
    if !unreached.is_empty() {
        return Err(eyre!(
            "could not read the uplinks of {}",
            unreached.join("; ")
        ));
    }
    if held.is_empty() {
        return Ok(Outcome::Skip(format!(
            "no uplink could be read{}",
            if deferred.is_empty() {
                String::new()
            } else {
                format!("; deferred: {}", deferred.join(", "))
            }
        )));
    }
    if !warns.is_empty() {
        return Ok(Outcome::Warn {
            observed: format!("{}{note}", warns.join("; ")),
            fix: "state `uplinks` (port, tor, torPort) for each site controller, and cable a \
                  second uplink to a second ToR"
                .to_string(),
        });
    }
    Ok(Outcome::Pass(format!("{}{note}", held.join("; "))))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::checklists::fabric::frr::fixture_section;
    use crate::fixture::Example;

    /// What lldpd 1.0.16 and iproute2 printed with two daemons across a veth pair: a ToR named
    /// `dc1-tor-01` with `ifname` port ids on `p0` and `p1`, and the link states.
    const REAL: &str = include_str!("fixtures/lldpd-linux.txt");

    fn real(heading: &str) -> String {
        fixture_section(REAL, heading)
    }

    fn two_uplinks() -> String {
        real("lldpcli show neighbors -f json0: two uplinks")
    }

    fn port(name: &str, tor: Option<&str>, tor_port: Option<&str>) -> Port {
        Port {
            name: name.to_string(),
            tor: tor.map(str::to_string),
            tor_port: tor_port.map(str::to_string),
        }
    }

    fn up() -> Vec<(String, Link)> {
        vec![("p0".to_string(), Link::Up), ("p1".to_string(), Link::Up)]
    }

    #[test]
    fn real_lldpd_output_is_read_by_interface() {
        let n = parse_neighbours(&two_uplinks()).unwrap();
        assert_eq!(
            n,
            [
                Neighbour {
                    interface: "p0".to_string(),
                    system: Some("dc1-tor-01".to_string()),
                    port_id: Some("Ethernet1_1".to_string()),
                    port_descr: Some("Ethernet1_1".to_string()),
                },
                Neighbour {
                    interface: "p1".to_string(),
                    system: Some("dc1-tor-01".to_string()),
                    port_id: Some("Ethernet1_2".to_string()),
                    port_descr: Some("Ethernet1_2".to_string()),
                },
            ]
        );
        // No neighbour at all is `{"lldp":[{}]}`: an empty list, not an error.
        assert_eq!(
            parse_neighbours(&real("lldpcli show neighbors -f json0: no neighbour")).unwrap(),
            []
        );
        assert_eq!(
            parse_neighbours("sudo: a password is required\n").unwrap_err(),
            "sudo: a password is required"
        );
    }

    #[test]
    fn real_iproute2_output_says_whether_a_link_is_up() {
        assert_eq!(parse_link(&real("ip -j link show dev eth0")), Link::Up);
        assert_eq!(
            parse_link(&real("ip -j link show dev np0")),
            Link::Down("DOWN".to_string())
        );
        assert_eq!(
            parse_link(&real("ip -j link show dev p9")),
            Link::Missing("Device \"p9\" does not exist.".to_string())
        );
        assert_eq!(
            parse_link(r#"[{"ifname":"p0","operstate":"UNKNOWN"}]"#),
            Link::Up
        );
        assert!(same_system("DC1-TOR-01.example.net", "dc1-tor-01"));
        assert!(!same_system("dc1-tor-01", "dc1-tor-010"));
    }

    /// The judge over each way an uplink can differ from the plan, on the real neighbours: both
    /// match and are named; a link that is down, a neighbour that is not there, a different ToR
    /// or port are each said; and with no ToR stated any neighbour counts.
    #[test]
    fn the_uplinks_are_judged_against_the_plan() {
        let n = parse_neighbours(&two_uplinks()).unwrap();
        let planned = vec![
            port("p0", Some("dc1-tor-01"), Some("Ethernet1_1")),
            port("p1", Some("dc1-tor-01.example.net"), Some("ethernet1_2")),
        ];
        assert_eq!(
            judge(&planned, &n, &up()),
            Ok("p0 -> dc1-tor-01 Ethernet1_1, p1 -> dc1-tor-01 Ethernet1_2".to_string())
        );
        let named = |tor, tor_port| vec![port("p0", tor, tor_port), port("p1", None, None)];
        let cases = [
            (
                "another ToR",
                judge(&named(Some("dc1-tor-02"), None), &n, &up()),
                "p0: the neighbour is dc1-tor-01 Ethernet1_1, the site definition says dc1-tor-02",
            ),
            (
                "another port",
                judge(&named(Some("dc1-tor-01"), Some("Ethernet1/9")), &n, &up()),
                "p0: the neighbour's port is Ethernet1_1, the site definition says Ethernet1/9",
            ),
            (
                "a link that is down",
                judge(
                    &planned,
                    &n,
                    &[
                        ("p0".to_string(), Link::Up),
                        ("p1".to_string(), Link::Down("DOWN".to_string())),
                    ],
                ),
                "p1: the link is DOWN",
            ),
            (
                "a neighbour that is gone",
                judge(&planned, &n[..1], &up()),
                "p1: the link is up but LLDP shows no neighbour",
            ),
            (
                "a device that is not there",
                judge(
                    &planned,
                    &n,
                    &[
                        ("p0".to_string(), Link::Up),
                        (
                            "p1".to_string(),
                            Link::Missing("Device \"p1\" does not exist.".to_string()),
                        ),
                    ],
                ),
                "p1: Device \"p1\" does not exist.",
            ),
        ];
        for (name, got, want) in cases {
            let problems = got.unwrap_err();
            assert!(problems.iter().any(|p| p == want), "{name}: {problems:?}");
        }
        assert_eq!(
            judge(&[port("p0", None, None), port("p1", None, None)], &n, &up()),
            Ok("p0 -> dc1-tor-01 Ethernet1_1, p1 -> dc1-tor-01 Ethernet1_2".to_string())
        );
    }

    /// The example with every controller's uplinks as the capture shows them: both ports on
    /// `dc1-tor-01`, ports `Ethernet1_1` and `Ethernet1_2`.
    fn matching_example() -> Example {
        let example = Example::new();
        for n in 1..=3 {
            example.splice(
                "site-def.yaml",
                &format!("{{ port: p0, tor: dc1-tor-01, torPort: Ethernet1/{n} }}"),
                "{ port: p0, tor: dc1-tor-01, torPort: Ethernet1_1 }",
            );
            example.splice(
                "site-def.yaml",
                &format!("{{ port: p1, tor: dc1-tor-02, torPort: Ethernet1/{n} }}"),
                "{ port: p1, tor: dc1-tor-01, torPort: Ethernet1_2 }",
            );
        }
        example
    }

    /// A stand-in `ssh` for every machine: the neighbours `lldp` and the link of `p0` and `p1`.
    fn site(dir: &std::path::Path, lldp: &str, link: &str) -> Runner {
        let path = dir.join("ssh");
        probe::write_script(
            &path,
            &format!(
                "echo '@@nico-pre:lldp@@'\ncat <<'NICO_EOF'\n{lldp}\nNICO_EOF\n\
                 for p in p0 p1; do echo \"@@nico-pre:link:$p@@\"; echo '{link}'; done\n\
                 printf '\\n@nico-pre-exit=0@\\n' >&2"
            ),
        );
        Runner::default().with_ssh_program(path)
    }

    const UP: &str = r#"[{"ifname":"p0","operstate":"UP"}]"#;

    /// The whole check: the matching site passes; the example as it is (the ToRs differ per
    /// port) fails naming what the capture does not show; a link that is down is named; and a
    /// refused `sudo` is an error carrying its message.
    #[test]
    fn the_check_reads_every_controller() {
        let example = matching_example();
        example.with_ctx(|ctx| {
            let dir = tempfile::tempdir().unwrap();
            let outcome =
                probe::with_test_runner(site(dir.path(), &two_uplinks(), UP), || run(ctx).unwrap());
            let Outcome::Pass(text) = &outcome else {
                panic!("{outcome:?}")
            };
            assert!(
                text.starts_with(
                    "sc1: p0 -> dc1-tor-01 Ethernet1_1, p1 -> dc1-tor-01 Ethernet1_2; sc2:"
                ),
                "{text}"
            );
            let down = r#"[{"ifname":"p0","operstate":"DOWN"}]"#;
            let outcome = check(ctx.sd, true, &site(dir.path(), &two_uplinks(), down)).unwrap();
            let Outcome::Fail { observed, .. } = &outcome else {
                panic!("{outcome:?}")
            };
            assert!(
                observed.contains("sc1: p0: the link is DOWN; p1: the link is DOWN"),
                "{observed}"
            );

            let broken = dir.path().join("broken");
            std::fs::create_dir(&broken).unwrap();
            let err = check(
                ctx.sd,
                true,
                &site(&broken, "sudo: a password is required", UP),
            )
            .unwrap_err()
            .to_string();
            assert!(err.contains("sc1: sudo: a password is required"), "{err}");
        });
        let example = Example::new();
        example.with_ctx(|ctx| {
            let dir = tempfile::tempdir().unwrap();
            let outcome = check(ctx.sd, true, &site(dir.path(), &two_uplinks(), UP)).unwrap();
            let Outcome::Fail { observed, .. } = &outcome else {
                panic!("{outcome:?}")
            };
            assert!(
                observed.contains("p1: the neighbour is dc1-tor-01 Ethernet1_2, the site definition says dc1-tor-02")
                    && observed.contains("p0: the neighbour's port is Ethernet1_1, the site definition says Ethernet1/1"),
                "{observed}"
            );
        });
    }

    /// One listed uplink and no list are warnings (the second is what the DPU has anyway); with
    /// no DPU the controller is read by its host name, and without a list its ports are
    /// unknown, so it is deferred; a port name that is not an interface name is an error.
    #[test]
    fn single_and_unstated_uplinks_warn_and_a_host_without_a_list_is_deferred() {
        let example = matching_example();
        example.splice(
            "site-def.yaml",
            "{ port: p1, tor: dc1-tor-01, torPort: Ethernet1_2 }]",
            "]",
        );
        example.with_ctx(|ctx| {
            let dir = tempfile::tempdir().unwrap();
            let outcome = check(ctx.sd, true, &site(dir.path(), &two_uplinks(), UP)).unwrap();
            let Outcome::Warn { observed, .. } = &outcome else {
                panic!("{outcome:?}")
            };
            assert!(
                observed.contains("sc1: one uplink only (p0): no path survives its loss"),
                "{observed}"
            );
        });
        let example = matching_example();
        example.splice(
            "site-def.yaml",
            "uplinks: [{ port: p0, tor: dc1-tor-01, torPort: Ethernet1_1 }, { port: p1, tor: dc1-tor-01, torPort: Ethernet1_2 }] }  # optional; what LLDP should report",
            "}",
        );
        example.with_ctx(|ctx| {
            let dir = tempfile::tempdir().unwrap();
            let outcome = check(ctx.sd, true, &site(dir.path(), &two_uplinks(), UP)).unwrap();
            let Outcome::Warn { observed, .. } = &outcome else {
                panic!("{outcome:?}")
            };
            assert!(
                observed.contains("sc1: `uplinks` is not stated, so the neighbours were counted"),
                "{observed}"
            );
            // With no DPU the unstated list cannot be defaulted: deferred, and the others pass.
            let outcome = check(ctx.sd, false, &site(dir.path(), &two_uplinks(), UP)).unwrap();
            let Outcome::Pass(text) = &outcome else {
                panic!("{outcome:?}")
            };
            assert!(
                text.starts_with("sc2:")
                    && text.ends_with("; deferred: the uplinks of sc1 (not stated, and the host's port names are not known)"),
                "{text}"
            );
        });
        let example = Example::new();
        example.splice(
            "site-def.yaml",
            "{ port: p0, tor: dc1-tor-01, torPort: Ethernet1/1 }",
            "{ port: 'p0; reboot', tor: x }",
        );
        example.with_ctx(|ctx| {
            let err = check(ctx.sd, true, &Runner::default())
                .unwrap_err()
                .to_string();
            assert!(
                err.contains("`p0; reboot` is not an interface name"),
                "{err}"
            );
        });
    }

    /// The reason is the line `sudo` prints about the command, not its warning about a hostname
    /// it cannot resolve.
    #[test]
    fn the_reason_skips_the_sudo_hostname_warning() {
        assert_eq!(
            parse_neighbours(
                "sudo: unable to resolve host dpu3: Temporary failure in name resolution\n\
                 sudo: lldpcli: command not found\n"
            )
            .unwrap_err(),
            "sudo: lldpcli: command not found"
        );
        assert_eq!(
            parse_neighbours(
                "sudo: unable to resolve host dpu3: Temporary failure in name resolution\n\
                 sudo: a password is required\n"
            )
            .unwrap_err(),
            "sudo: a password is required"
        );
        // Only the warning: there is no other reason to give.
        assert_eq!(
            parse_neighbours("sudo: unable to resolve host dpu3: Name or service not known\n")
                .unwrap_err(),
            "no output"
        );
    }

    /// What tcpdump 4.99.3 printed for a frame lldpd 1.0.16 sent across a veth pair (captured in
    /// a container): the frame as hex, its stderr, and the stderr of a capture that got no frame
    /// and of one on an interface that is not there.
    const CAPTURED: &str = include_str!("fixtures/tcpdump-lldp-linux.txt");

    fn captured_section(heading: &str) -> String {
        fixture_section(CAPTURED, heading)
    }

    /// A real frame is decoded to the ToR's name, port id and port description; a capture that
    /// listened and got nothing is no neighbour; one that could not listen gives its reason; and
    /// bytes that are not LLDP are said so.
    #[test]
    fn a_real_captured_frame_is_decoded() {
        let frame = captured_section("a frame: stdout");
        assert_eq!(
            parse_capture("p0", &frame, &captured_section("a frame: stderr")),
            Ok(Some(Neighbour {
                interface: "p0".to_string(),
                system: Some("dc1-tor-01".to_string()),
                port_id: Some("Ethernet1_1".to_string()),
                port_descr: Some("Ethernet1_1".to_string()),
            }))
        );
        assert_eq!(
            parse_capture("p1", "", &captured_section("no frame: stderr")),
            Ok(None)
        );
        assert_eq!(
            parse_capture("p9", "", &captured_section("no such interface: stderr")),
            Err("tcpdump: p9: No such device exists".to_string())
        );
        assert_eq!(
            parse_capture("p0", "", "sudo: tcpdump: command not found\n"),
            Err("sudo: tcpdump: command not found".to_string())
        );
        // An ARP frame where an LLDP one was asked for.
        assert_eq!(
            parse_capture(
                "p0",
                "\t0x0000:  ffff ffff ffff 0202 0202 0202 0806 0001\n",
                ""
            ),
            Err("the frame captured is not an LLDP frame".to_string())
        );
    }

    /// The fields a frame can carry in other forms: a port id that is a MAC address is printed in
    /// colon form, a VLAN tag before the type is passed over, and a frame cut short gives what
    /// came before the cut.
    #[test]
    fn a_frame_is_decoded_in_its_other_forms() {
        let header = |tagged: bool| {
            let mut f = vec![0x01, 0x80, 0xc2, 0x00, 0x00, 0x0e, 2, 2, 2, 2, 2, 2];
            if tagged {
                f.extend([0x81, 0x00, 0x00, 0x64]);
            }
            f.extend([0x88, 0xcc]);
            f
        };
        let tlv = |kind: u8, value: &[u8]| {
            let mut t = vec![kind << 1, value.len() as u8];
            t.extend(value);
            t
        };
        let mut frame = header(true);
        frame.extend(tlv(2, &[3, 0x02, 0x00, 0x00, 0x00, 0x1b, 0xaa]));
        frame.extend(tlv(5, b"dc1-tor-02"));
        frame.extend(tlv(0, &[]));
        let n = decode_frame("p1", &frame).unwrap();
        assert_eq!(
            (n.system.as_deref(), n.port_id.as_deref(), n.port_descr),
            (Some("dc1-tor-02"), Some("02:00:00:00:1b:aa"), None)
        );
        // Cut in the middle of the system name: the port id before it is kept.
        let n = decode_frame("p1", &frame[..frame.len() - 6]).unwrap();
        assert_eq!(
            (n.system, n.port_id.as_deref()),
            (None, Some("02:00:00:00:1b:aa"))
        );
        assert_eq!(decode_frame("p1", &header(false)[..13]), None);
    }

    /// A stand-in `ssh` for a machine with no LLDP daemon: `lldpcli` is not found, the links are
    /// up, and each uplink's capture printed `out` and `err`.
    fn site_without_lldpd(dir: &std::path::Path, out: &str, err: &str) -> Runner {
        let path = dir.join("ssh");
        probe::write_script(
            &path,
            &format!(
                "echo '@@nico-pre:lldp@@'\necho 'sudo: lldpcli: command not found'\n\
                 for p in p0 p1; do echo \"@@nico-pre:link:$p@@\"; echo '{UP}'; done\n\
                 for p in p0 p1; do\n\
                 echo \"@@nico-pre:capture:$p@@\"\ncat <<'NICO_EOF'\n{out}\nNICO_EOF\n\
                 echo \"@@nico-pre:capture-err:$p@@\"\ncat <<'NICO_EOF'\n{err}\nNICO_EOF\n\
                 done\n\
                 printf '\\n@nico-pre-exit=0@\\n' >&2"
            ),
        );
        Runner::default().with_ssh_program(path)
    }

    /// The whole check on a site whose DPUs run no LLDP daemon: the frames captured are judged as
    /// `lldpcli`'s neighbours are (a pass, and a ToR port that differs is named); a capture that
    /// gets no frame is an uplink with no neighbour; and with no `tcpdump` either the check is an
    /// error that gives both reasons.
    #[test]
    fn without_an_lldp_daemon_the_captured_frames_are_judged() {
        let frame = captured_section("a frame: stdout");
        let listened = captured_section("a frame: stderr");
        // Both uplinks' captures print the one real frame: the ToR dc1-tor-01, port Ethernet1_1.
        let example = Example::new();
        for n in 1..=3 {
            example.splice(
                "site-def.yaml",
                &format!("{{ port: p0, tor: dc1-tor-01, torPort: Ethernet1/{n} }}"),
                "{ port: p0, tor: dc1-tor-01, torPort: Ethernet1_1 }",
            );
            example.splice(
                "site-def.yaml",
                &format!("{{ port: p1, tor: dc1-tor-02, torPort: Ethernet1/{n} }}"),
                "{ port: p1, tor: dc1-tor-01, torPort: Ethernet1_1 }",
            );
        }
        example.with_ctx(|ctx| {
            let dir = tempfile::tempdir().unwrap();
            let runner = site_without_lldpd(dir.path(), &frame, &listened);
            let outcome = check(ctx.sd, true, &runner).unwrap();
            let Outcome::Pass(text) = &outcome else {
                panic!("{outcome:?}")
            };
            assert!(
                text.starts_with(
                    "sc1: p0 -> dc1-tor-01 Ethernet1_1, p1 -> dc1-tor-01 Ethernet1_1; sc2:"
                ),
                "{text}"
            );

            let quiet = captured_section("no frame: stderr");
            let outcome = check(ctx.sd, true, &site_without_lldpd(dir.path(), "", &quiet)).unwrap();
            let Outcome::Fail { observed, .. } = &outcome else {
                panic!("{outcome:?}")
            };
            assert!(
                observed.contains("sc1: p0: the link is up but LLDP shows no neighbour"),
                "{observed}"
            );

            let none = "sudo: tcpdump: command not found";
            let err = check(ctx.sd, true, &site_without_lldpd(dir.path(), "", none))
                .unwrap_err()
                .to_string();
            assert!(
                err.contains(
                    "sc1: no LLDP daemon answered (sudo: lldpcli: command not found) and the \
                     capture on p0 failed (sudo: tcpdump: command not found)"
                ),
                "{err}"
            );
        });
        // The example as it is states another ToR for p1 and other ports: named from the frames.
        let example = Example::new();
        example.with_ctx(|ctx| {
            let dir = tempfile::tempdir().unwrap();
            let runner = site_without_lldpd(dir.path(), &frame, &listened);
            let outcome = check(ctx.sd, true, &runner).unwrap();
            let Outcome::Fail { observed, .. } = &outcome else {
                panic!("{outcome:?}")
            };
            assert!(
                observed.contains("p1: the neighbour is dc1-tor-01 Ethernet1_1, the site definition says dc1-tor-02")
                    && observed.contains("p0: the neighbour's port is Ethernet1_1, the site definition says Ethernet1/1"),
                "{observed}"
            );
        });
    }

    /// The script captures only when `lldpcli` gave no answer, on every uplink at once, received
    /// frames only, for the wait the runner is given time for.
    #[test]
    fn the_script_captures_when_lldpcli_gives_no_answer() {
        let s = script(&[port("p0", None, None), port("p1", None, None)]);
        assert!(s.contains("if [ \"$st\" != 0 ]; then"), "{s}");
        assert!(s.contains("for p in p0 p1; do"), "{s}");
        assert!(
            s.contains(
                "sudo timeout 70 tcpdump -i \"$p\" -Q in -c 1 -xx ether proto 0x88cc \
                 >\"$d/$p.out\" 2>\"$d/$p.err\" &"
            ),
            "{s}"
        );
    }
}
