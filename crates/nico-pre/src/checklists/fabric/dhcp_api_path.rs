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

//! `fabric.dhcp.api-path`: a relayed DHCP request from a probe host reaches the NICo DHCP server,
//! and the server's Kea hook reaches the NICo API; the two are told apart.
//!
//! Each probe host sends DHCPDISCOVERs to the DHCP VIP as a relay agent would, in two steps:
//!
//! 1. One packet whose vendor class (option 60) is not valid UTF-8. The hook rejects it before it
//!    calls the API and logs "Invalid UTF-8 byte string for vendor_class", at once. A new such line
//!    in the `nico-dhcp` pod's log (the count before and after the packet) shows the packet
//!    reached the DHCP server. A probe host whose packet leaves no line is reported and goes no
//!    further.
//! 2. For a probe host that reached the server, a few packets whose relay address (`giaddr`) is a
//!    TEST-NET address that no NICo segment has. The hook calls the API, the API refuses the
//!    request ("No network segment defined for relay addresses") and the hook drops it, so nothing
//!    is allocated and no interface is created. The log line for each packet, found by its MAC,
//!    carries the API's gRPC status: a status means the API answered; a transport, TLS or timeout
//!    error, or no line within the hook's own timeouts, means the DHCP pod cannot reach the API.
//!
//! Nothing comes back to the sender; the evidence is the log, read with `kubectl` on a site
//! controller. The check is run from the probe hosts of the site definition, so it also shows the
//! path from each of them to the VIP over UDP 67.

use std::hash::{BuildHasher, Hasher, RandomState};
use std::net::{IpAddr, Ipv4Addr};
use std::time::{SystemTime, UNIX_EPOCH};

use eyre::eyre;

use super::frr::Sections;
use super::vantage::probe_hosts;
use crate::harness::{Ctx, Outcome};
use crate::probe::{self, Runner, Target};
use crate::sitedef::{SiteController, SiteDef};

/// The namespace Core is deployed in (`setup.sh`'s default).
const NAMESPACE: &str = "nico-system";
/// The relay address of the packets: TEST-NET-1, which no segment has.
const GIADDR: &str = "192.0.2.1";
/// Packets per probe host in the second step, each from its own MAC.
const PER_VANTAGE: usize = 2;
/// The DHCP server port.
const PORT: &str = "67";
/// Seconds the first step waits after its packet, for the hook to log it.
const REACH_SETTLE: &str = "3";
/// The longest the second step waits for the hook's answers, in seconds: the hook's API client
/// waits up to 5 seconds for the name and 5 for the connection, so an unreachable API logs its
/// error within about 10.
const API_WAIT: u32 = 15;
/// The line the hook logs for a vendor class that is not UTF-8.
const REACH_LINE: &str = "Invalid UTF-8 byte string for vendor_class";

/// The program a probe host runs: `python3 -c SENDER <server> <port> <giaddr> <mode> <mac>...`.
/// One DHCPDISCOVER per MAC, relayed (hops 1, `giaddr`, Option 82), from source port 67 when it
/// can be bound and from any port when not; `mode` `invalid-vendor` adds a vendor class that is
/// not UTF-8. It prints `sent <mac>` for each.
const SENDER: &str = r#"
import socket, struct, sys
server, port, giaddr, mode, *macs = sys.argv[1:]
def opt(c, d):
    return bytes([c, len(d)]) + d
s = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
try:
    s.bind(("", 67))
except OSError:
    pass
for m in macs:
    mac = bytes.fromhex(m.replace(":", ""))
    xid = int.from_bytes(mac[2:], "big")
    head = struct.pack("!BBBBIHH4s4s4s4s16s64s128s", 1, 1, 6, 1, xid, 0, 0, bytes(4), bytes(4), bytes(4), socket.inet_aton(giaddr), mac + bytes(10), bytes(64), bytes(128))
    vendor = opt(60, b"\xff\xfe\xfd") if mode == "invalid-vendor" else b""
    body = opt(53, bytes([1])) + opt(55, bytes([1, 3, 6, 15, 42, 66, 67])) + vendor + opt(82, opt(1, b"nico-pre") + opt(2, b"nico-pre")) + bytes([255])
    s.sendto(head + bytes([99, 130, 83, 99]) + body, (server, int(port)))
    print("sent " + m)
"#;

pub(super) fn run(ctx: &Ctx) -> eyre::Result<Outcome> {
    check(ctx.sd, &probe::shared())
}

/// `count` distinct MACs, locally administered (`02:...`) so no vendor owns them.
fn random_macs(count: usize) -> Vec<String> {
    let state = RandomState::new();
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    (0..count)
        .map(|i| {
            let mut h = state.build_hasher();
            h.write_usize(i);
            h.write_u128(nanos);
            let v = h.finish().to_be_bytes();
            format!(
                "02:{:02x}:{:02x}:{:02x}:{:02x}:{:02x}",
                v[3], v[4], v[5], v[6], v[7]
            )
        })
        .collect()
}

/// The script a site controller runs for the first step: the DHCP pods, then the number of
/// "not UTF-8" lines they logged in the last two minutes. With `settle` it first waits for the
/// hook to log the packet just sent; without it, it reads the count before the packet.
fn reach_script(settle: bool) -> String {
    let wait = if settle {
        format!("sleep {REACH_SETTLE}\n")
    } else {
        String::new()
    };
    format!(
        "{wait}out=$(kubectl -n {NAMESPACE} get pods -o name 2>&1); st=$?\n\
         echo '@@nico-pre:pods@@'; printf '%s\\nstatus=%s\\n' \"$out\" \"$st\"\n\
         [ \"$st\" = 0 ] || exit 0\n\
         n=0\n\
         for p in $(printf '%s\\n' \"$out\" | grep -E 'nico-dhcp|carbide-dhcp'); do\n\
         c=$(kubectl -n {NAMESPACE} logs \"$p\" --since=2m 2>&1 | grep -c '{REACH_LINE}')\n\
         n=$((n+c))\n\
         done\n\
         echo '@@nico-pre:reach@@'; echo \"$n\"\n"
    )
}

/// The script a site controller runs for the second step, once the packets are sent: it polls
/// until every MAC has an error line or [`API_WAIT`] seconds have passed, then prints the DHCP
/// pods' logs cut to the lines that name one of the MACs, each pod under a `@@nico-pre:` line.
fn log_script(macs: &[String]) -> String {
    let pattern = macs.join("|");
    let expected = macs.len();
    format!(
        "out=$(kubectl -n {NAMESPACE} get pods -o name 2>&1); st=$?\n\
         echo '@@nico-pre:pods@@'; printf '%s\\nstatus=%s\\n' \"$out\" \"$st\"\n\
         [ \"$st\" = 0 ] || exit 0\n\
         pods=$(printf '%s\\n' \"$out\" | grep -E 'nico-dhcp|carbide-dhcp')\n\
         i=0\n\
         while [ $i -lt {API_WAIT} ]; do\n\
         n=0\n\
         for p in $pods; do\n\
         c=$(kubectl -n {NAMESPACE} logs \"$p\" --since=5m 2>&1 | grep -i -E '{pattern}' | grep -c 'machine discovery')\n\
         n=$((n+c))\n\
         done\n\
         [ \"$n\" -ge {expected} ] && break\n\
         i=$((i+1)); sleep 1\n\
         done\n\
         for p in $pods; do\n\
         echo \"@@nico-pre:log:$p@@\"\n\
         kubectl -n {NAMESPACE} logs \"$p\" --since=5m 2>&1 | grep -i -E '{pattern}'\n\
         done\n"
    )
}

/// What the hook's log line for one packet says about the API.
#[derive(Debug, Clone, PartialEq)]
enum Answer {
    /// The API answered with a gRPC status (any status that is not a failure to get through).
    Answered { code: String, message: String },
    /// The hook could not get an answer: a transport, TLS, timeout or authentication error.
    Failed(String),
}

/// gRPC status codes that say the request did not get through to the API's handler.
const NOT_THROUGH: [&str; 4] = [
    "Unavailable",
    "DeadlineExceeded",
    "Unauthenticated",
    "PermissionDenied",
];

/// The part of `text` after `start`, up to `end`.
fn between<'a>(text: &'a str, start: &str, end: &str) -> Option<&'a str> {
    let rest = text.split_once(start)?.1;
    Some(rest.split_once(end).map_or(rest, |(v, _)| v))
}

/// Reads one log line that names a packet's MAC. Only the hook's "Error getting info back from the
/// machine discovery" line says what the API did; any other line is not an answer.
fn judge_line(line: &str) -> Option<Answer> {
    if !line.contains("Error getting info back from the machine discovery") {
        return None;
    }
    let err = between(line, " err=", " api_url=").unwrap_or("").trim();
    match between(line, "Status { code: ", ",") {
        Some(code) if !NOT_THROUGH.contains(&code) => Some(Answer::Answered {
            code: code.to_string(),
            message: between(line, "message: \"", "\"").unwrap_or("").to_string(),
        }),
        Some(code) => Some(Answer::Failed(format!(
            "the API's status was {code}: {}",
            between(line, "message: \"", "\"").unwrap_or(err)
        ))),
        None => Some(Answer::Failed(err.to_string())),
    }
}

/// The answer for one MAC from the sections of the DHCP pods' logs: the pod and the answer.
fn find_answer<'a>(sections: &'a Sections, mac: &str) -> Option<(&'a str, Answer)> {
    sections
        .entries()
        .iter()
        .filter_map(|(label, text)| Some((label.strip_prefix("log:")?, text)))
        .find_map(|(pod, text)| {
            text.lines()
                .filter(|l| l.to_ascii_lowercase().contains(mac))
                .find_map(judge_line)
                .map(|a| (pod, a))
        })
}

/// One probe host's packets of the second step.
struct Sent {
    vantage: String,
    macs: Vec<String>,
}

/// What a probe host's send said: the MACs it delivered, or why it could not send.
fn send(
    runner: &Runner,
    target: &Target,
    vip: &str,
    mode: &str,
    macs: &[String],
) -> Result<Vec<String>, String> {
    let mut argv: Vec<&str> = vec!["python3", "-c", SENDER, vip, PORT, GIADDR, mode];
    argv.extend(macs.iter().map(String::as_str));
    let out = runner.run(target, &argv, None).map_err(|e| e.to_string())?;
    if out.status == 127 {
        return Err("`python3` is not installed there".to_string());
    }
    let text = out.stdout_text();
    let delivered: Vec<String> = macs
        .iter()
        .filter(|m| text.lines().any(|l| l.trim() == format!("sent {m}")))
        .cloned()
        .collect();
    if delivered.len() != macs.len() {
        let why = out
            .stderr_text()
            .lines()
            .find(|l| !l.trim().is_empty())
            .unwrap_or("no output")
            .to_string();
        return Err(format!("could not send the packets ({why})"));
    }
    Ok(delivered)
}

/// Runs `script` on the first site controller that can list the pods; the controller's name and
/// what it printed. A controller that cannot is passed over, and none that can is an error.
fn read_logs<'a>(
    runner: &Runner,
    controllers: &'a [SiteController],
    script: &str,
) -> Result<(&'a str, Sections), String> {
    let mut unread = Vec::new();
    for sc in controllers {
        let target = Target::Ssh(sc.host_name.clone());
        match super::kube::read(runner, &target, script) {
            Ok(sections) => match super::kube::value(&sections, "pods") {
                Ok(_) => return Ok((sc.host_name.as_str(), sections)),
                Err(e) => unread.push(format!(
                    "{}: cannot list the pods with kubectl: {e}",
                    sc.host_name
                )),
            },
            Err(e) => unread.push(format!("{}: {e}", sc.host_name)),
        }
    }
    Err(format!(
        "could not read the DHCP pods' logs from {}",
        unread.join("; ")
    ))
}

/// The number of "not UTF-8" lines and the number of DHCP pods a reach read found.
fn reach_count(sections: &Sections) -> (u64, usize) {
    let count = sections
        .get("reach")
        .and_then(|v| v.trim().parse().ok())
        .unwrap_or(0);
    let pods = super::kube::value(sections, "pods").map_or(0, |v| {
        v.lines()
            .filter(|l| l.contains("nico-dhcp") || l.contains("carbide-dhcp"))
            .count()
    });
    (count, pods)
}

fn check(sd: &SiteDef, runner: &Runner) -> eyre::Result<Outcome> {
    let vip = sd.network.service_vips.dhcp;
    let IpAddr::V4(vip) = vip else {
        return Ok(Outcome::Skip(
            "serviceVips.dhcp is an IPv6 address: only DHCPv4 is probed".to_string(),
        ));
    };
    let controllers = &sd.hosts.site_controllers;
    if controllers.is_empty() {
        return Ok(Outcome::Skip("no site controller stated".to_string()));
    }
    let (vantages, deferred) = probe_hosts(sd);
    if vantages.is_empty() {
        return Ok(Outcome::Skip(format!(
            "no vantage point stated: {}",
            deferred.join(", ")
        )));
    }
    let vip_text = vip.to_string();

    // First step: one packet per probe host the hook rejects at once; a new line in the log shows
    // it reached the server. The count before the first packet is the baseline.
    let (from, baseline) =
        read_logs(runner, controllers, &reach_script(false)).map_err(|e| eyre!(e))?;
    let (mut seen, pods) = reach_count(&baseline);
    if pods == 0 {
        return Ok(Outcome::Fail {
            observed: format!("no nico-dhcp pod in {NAMESPACE} (read from {from})"),
            fix: "deploy Core (`setup.sh` phase 6) and run this again with the DHCP server up"
                .to_string(),
        });
    }
    let mut cannot_send = Vec::new();
    let mut not_reached: Vec<String> = Vec::new();
    let mut reached = Vec::new();
    for v in &vantages {
        let mac = random_macs(1);
        if let Err(e) = send(runner, &v.target, &vip_text, "invalid-vendor", &mac) {
            cannot_send.push(format!("{}: {e}", v.name));
            continue;
        }
        let (_, after) =
            read_logs(runner, controllers, &reach_script(true)).map_err(|e| eyre!(e))?;
        let (count, _) = reach_count(&after);
        if count > seen {
            reached.push(v);
        } else {
            not_reached.push(v.name.clone());
        }
        seen = seen.max(count);
    }
    if !cannot_send.is_empty() {
        return Err(eyre!("could not send from {}", cannot_send.join("; ")));
    }

    // Second step, for the probe hosts that reached the server: packets the API refuses.
    let mut sent: Vec<Sent> = Vec::new();
    for v in reached {
        let macs = random_macs(PER_VANTAGE);
        match send(runner, &v.target, &vip_text, "plain", &macs) {
            Ok(delivered) => sent.push(Sent {
                vantage: v.name.clone(),
                macs: delivered,
            }),
            Err(e) => cannot_send.push(format!("{}: {e}", v.name)),
        }
    }
    if !cannot_send.is_empty() {
        return Err(eyre!("could not send from {}", cannot_send.join("; ")));
    }
    let sections = if sent.is_empty() {
        Sections::default()
    } else {
        let all: Vec<String> = sent.iter().flat_map(|s| s.macs.clone()).collect();
        read_logs(runner, controllers, &log_script(&all))
            .map_err(|e| eyre!(e))?
            .1
    };
    Ok(judge(&sent, &not_reached, &sections, vip, from))
}

/// Judges the two steps: the probe hosts whose first packet left no line (`not_reached`), and what
/// the DHCP pods' logs say about the packets `sent` by the others.
fn judge(
    sent: &[Sent],
    not_reached: &[String],
    sections: &Sections,
    vip: Ipv4Addr,
    from: &str,
) -> Outcome {
    let all: usize = sent.iter().map(|s| s.macs.len()).sum();
    let mut fails: Vec<String> = not_reached
        .iter()
        .map(|v| {
            format!(
                "{v}: its packet never reached the DHCP server (no new \"{REACH_LINE}\" line in the nico-dhcp log) sent to {vip}:{PORT}"
            )
        })
        .collect();
    let mut warns = Vec::new();
    let mut answered = Vec::new();
    for s in sent {
        let mut missing = Vec::new();
        for mac in &s.macs {
            match find_answer(sections, mac) {
                Some((pod, Answer::Answered { code, message })) => {
                    answered.push(format!("{pod}: {code} {message}"));
                }
                Some((pod, Answer::Failed(why))) => {
                    fails.push(format!(
                        "{}: the DHCP server received the packet ({mac}) but its hook could not reach the API on {pod}: {why}",
                        s.vantage
                    ));
                }
                None => missing.push(mac.clone()),
            }
        }
        if missing.len() == s.macs.len() {
            fails.push(format!(
                "{}: the DHCP server received the probe host's first packet, but its hook gave no answer from the API within {API_WAIT} seconds for either packet ({}): it cannot reach the API",
                s.vantage,
                missing.join(", ")
            ));
        } else if !missing.is_empty() {
            warns.push(format!(
                "{}: one packet ({}) has no answer from the API in the nico-dhcp log",
                s.vantage,
                missing.join(", ")
            ));
        }
    }
    if !fails.is_empty() {
        return Outcome::Fail {
            observed: fails.join("; "),
            fix: format!(
                "for a packet that never arrived: the route from that probe host to {vip} and UDP 67 (`fabric.vip.return-path`), and that nico-dhcp is running; \
                 for a hook that cannot reach the API: the nico-dhcp pod's DNS, route, network policy or certificate toward nico-api"
            ),
        };
    }
    if !warns.is_empty() {
        return Outcome::Warn {
            observed: warns.join("; "),
            fix: "a lost datagram is possible; run it again".to_string(),
        };
    }
    answered.sort();
    answered.dedup();
    Outcome::Pass(format!(
        "{all} packets from {} vantage points reached the DHCP server at {vip} and its hook reached the API ({}); logs read from {from}",
        sent.len(),
        answered.join("; ")
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::checklists::fabric::frr::fixture_section;
    use crate::fixture::Example;

    /// What the hook logged on nvex-lab (`nico-dhcp`, Kea with the NICo hook): a request with a
    /// vendor class that is not UTF-8, and one whose relay address the API has no segment for,
    /// each with the line `LOG_CARBIDE_PKT4_RECV` after it. Copied from the pod's log.
    const REAL: &str = include_str!("fixtures/nico-dhcp-log-linux.txt");

    fn real(heading: &str) -> String {
        fixture_section(REAL, heading)
    }

    /// The real lines read: a gRPC status from the API is an answer, with its code and message;
    /// the invalid-vendor-class line and the callout line say nothing about the API.
    #[test]
    fn real_log_lines_are_read() {
        let text = real("api refused the relay address");
        let answers: Vec<Answer> = text.lines().filter_map(judge_line).collect();
        assert_eq!(
            answers,
            [Answer::Answered {
                code: "Internal".to_string(),
                message:
                    "Internal error: No network segment defined for relay addresses: [192.0.2.1]"
                        .to_string()
            }]
        );
        assert!(
            real("invalid vendor class")
                .lines()
                .all(|l| judge_line(l).is_none())
        );
    }

    /// Lines for a hook that cannot get through (written by hand: no such failure was captured):
    /// an error that is no gRPC status, and statuses that say the request did not reach the
    /// handler, are failures; any other status is an answer.
    #[test]
    fn a_hook_that_cannot_get_through_is_a_failure() {
        let line = |err: &str| {
            format!(
                "2026-12-10 22:29:08.865 ERROR [kea-dhcp4.carbide-rust/8.1] LOG_CARBIDE_GENERIC Carbide: crates/dhcp/src/discovery.rs:487:dhcp::discovery - Error getting info back from the machine discovery: mac=02:AA:BB:CC:DD:EE addr=192.0.2.1 err={err} api_url=https://nico-api.nico-system.svc.cluster.local:1079"
            )
        };
        let transport = judge_line(&line(
            "unable to discover machine via Carbide: transport error",
        ));
        assert_eq!(
            transport,
            Some(Answer::Failed(
                "unable to discover machine via Carbide: transport error".to_string()
            ))
        );
        assert_eq!(
            NOT_THROUGH,
            [
                "Unavailable",
                "DeadlineExceeded",
                "Unauthenticated",
                "PermissionDenied"
            ]
        );
        for code in NOT_THROUGH {
            let l = line(&format!(
                "unable to discover machine via Carbide: Status {{ code: {code}, message: \"x y\", metadata: MetadataMap {{ headers: {{}} }} }}"
            ));
            assert!(
                matches!(judge_line(&l), Some(Answer::Failed(w)) if w.contains(code) && w.contains("x y")),
                "{code}"
            );
        }
        let ok = line(
            "unable to discover machine via Carbide: Status { code: NotFound, message: \"no\", metadata: MetadataMap { headers: {} } }",
        );
        assert!(
            matches!(judge_line(&ok), Some(Answer::Answered { code, .. }) if code == "NotFound")
        );
    }

    /// The MACs are distinct, locally administered unicast, in the form the log prints (the log
    /// upper-cases them, which the match ignores).
    #[test]
    fn the_macs_are_distinct_and_locally_administered() {
        let macs = random_macs(6);
        let mut unique = macs.clone();
        unique.sort();
        unique.dedup();
        assert_eq!(unique.len(), 6, "{macs:?}");
        for m in &macs {
            assert!(
                m.len() == 17
                    && m.starts_with("02:")
                    && m.chars()
                        .all(|c| c == ':' || c.is_ascii_digit() || ('a'..='f').contains(&c)),
                "{m}"
            );
        }
        let again = random_macs(6);
        assert!(
            macs.iter().all(|m| !again.contains(m)),
            "{macs:?} {again:?}"
        );
    }

    /// The scripts hold what the check means: the namespace, the pod pattern, the count of the
    /// "not UTF-8" lines over two minutes (with a pause only after the packet), and the poll of
    /// the second step with its limit and the MACs it greps for.
    #[test]
    fn the_scripts_are_what_the_check_means() {
        let before = reach_script(false);
        let after = reach_script(true);
        for want in [
            "kubectl -n nico-system get pods -o name",
            "grep -E 'nico-dhcp|carbide-dhcp'",
            "kubectl -n nico-system logs \"$p\" --since=2m 2>&1 | grep -c 'Invalid UTF-8 byte string for vendor_class'",
            "echo '@@nico-pre:reach@@'; echo \"$n\"",
        ] {
            assert!(before.contains(want), "{want}: {before}");
            assert!(after.contains(want), "{want}: {after}");
        }
        assert!(!before.contains("sleep"), "{before}");
        assert!(after.starts_with("sleep 3\n"), "{after}");

        let s = log_script(&[
            "02:aa:bb:cc:dd:ee".to_string(),
            "02:11:22:33:44:55".to_string(),
        ]);
        for want in [
            "kubectl -n nico-system get pods -o name",
            "grep -E 'nico-dhcp|carbide-dhcp'",
            "while [ $i -lt 15 ]",
            "[ \"$n\" -ge 2 ] && break",
            "kubectl -n nico-system logs \"$p\" --since=5m 2>&1 | grep -i -E '02:aa:bb:cc:dd:ee|02:11:22:33:44:55' | grep -c 'machine discovery'",
            "kubectl -n nico-system logs \"$p\" --since=5m 2>&1 | grep -i -E '02:aa:bb:cc:dd:ee|02:11:22:33:44:55'\n",
        ] {
            assert!(s.contains(want), "{want}: {s}");
        }
    }

    /// The program run here against a local socket: one DISCOVER per MAC, relayed with the relay
    /// address and Option 82, `sent <mac>` printed for each; the mode `invalid-vendor` adds a
    /// vendor class that is not UTF-8 and the mode `plain` does not. Skipped where `python3` is not.
    #[test]
    fn the_sender_builds_relayed_discovers() {
        if std::process::Command::new("python3")
            .arg("--version")
            .output()
            .is_err()
        {
            return;
        }
        for mode in ["plain", "invalid-vendor"] {
            let socket = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
            socket
                .set_read_timeout(Some(std::time::Duration::from_secs(10)))
                .unwrap();
            let port = socket.local_addr().unwrap().port().to_string();
            let macs = ["02:aa:bb:cc:dd:ee", "02:11:22:33:44:55"];
            let out = std::process::Command::new("python3")
                .args(["-c", SENDER, "127.0.0.1", &port, GIADDR, mode])
                .args(macs)
                .output()
                .unwrap();
            let text = String::from_utf8_lossy(&out.stdout).to_string();
            assert_eq!(
                text,
                "sent 02:aa:bb:cc:dd:ee\nsent 02:11:22:33:44:55\n",
                "{mode}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            for mac in macs {
                let mut buf = [0u8; 600];
                let n = socket.recv(&mut buf).unwrap();
                let d = &buf[..n];
                let want: Vec<u8> = mac
                    .split(':')
                    .map(|b| u8::from_str_radix(b, 16).unwrap())
                    .collect();
                assert_eq!(
                    (d[0], d[1], d[2], d[3]),
                    (1, 1, 6, 1),
                    "op, htype, hlen, hops"
                );
                assert_eq!(&d[24..28], &[192, 0, 2, 1], "giaddr");
                assert_eq!(&d[28..34], &want[..], "chaddr");
                assert_eq!(&d[236..240], &[99, 130, 83, 99], "magic cookie");
                assert_eq!(&d[240..243], &[53, 1, 1], "DHCPDISCOVER");
                let opts = &d[240..];
                // The vendor class that is not UTF-8, only in that mode.
                let vendor = [60u8, 3, 0xff, 0xfe, 0xfd];
                assert_eq!(
                    opts.windows(vendor.len()).any(|w| w == vendor),
                    mode == "invalid-vendor",
                    "{mode}"
                );
                // Option 82 with circuit id and remote id, then the end option.
                let tail = [
                    82u8, 20, 1, 8, b'n', b'i', b'c', b'o', b'-', b'p', b'r', b'e', 2, 8, b'n',
                    b'i', b'c', b'o', b'-', b'p', b'r', b'e', 255,
                ];
                assert!(opts.ends_with(&tail), "{opts:?}");
            }
        }
    }

    /// What a read of the "not UTF-8" count prints in the stand-in `ssh`.
    #[derive(Clone, Copy, PartialEq)]
    enum Reach {
        /// Every packet of the first step leaves a new line.
        Always,
        /// None does.
        Never,
        /// Only the first probe host's does.
        First,
    }

    /// The stand-in `ssh` for the whole check, as a builder.
    struct Stand<'a> {
        /// What the sender prints, when not `sent <mac>` for each MAC it was given.
        python_out: Option<&'a str>,
        /// The exit status of the sender.
        python_exit: i32,
        /// The sender prints only the first MAC it was given.
        one_mac: bool,
        /// What `sc1` prints for any `kubectl` read.
        sc1_out: Option<&'a str>,
        /// The DHCP pods' names, one per line.
        pods: &'a str,
        /// The log line printed for each MAC in the second step (`@MAC@` is the MAC upper-cased,
        /// as the log prints it); empty prints none.
        log_line: &'a str,
        reach: Reach,
    }

    impl Default for Stand<'_> {
        fn default() -> Self {
            Stand {
                python_out: None,
                python_exit: 0,
                one_mac: false,
                sc1_out: None,
                pods: "pod/nico-dhcp-68b588d8dc-7gkt2",
                log_line: REFUSED,
                reach: Reach::Always,
            }
        }
    }

    impl Stand<'_> {
        /// Builds the stand-in in a fresh state directory under `dir`, and returns the runner
        /// with the directory, where `modes` lists the mode of each send, in order.
        fn build(&self, dir: &std::path::Path) -> (Runner, std::path::PathBuf) {
            static N: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
            let state = dir.join(format!(
                "state{}",
                N.fetch_add(1, std::sync::atomic::Ordering::SeqCst)
            ));
            std::fs::create_dir_all(&state).unwrap();
            let path = dir.join("ssh");
            let macs = "grep -o -E '02(:[0-9a-f]{2}){5}' | sort -u";
            let python = match self.python_out {
                Some(o) => format!("cat <<'NICO_EOF'\n{o}\nNICO_EOF"),
                None if self.one_mac => format!(
                    "echo \"$*\" | {macs} | head -1 | while read m; do echo \"sent $m\"; done"
                ),
                None => format!("echo \"$*\" | {macs} | while read m; do echo \"sent $m\"; done"),
            };
            let sc1 = self.sc1_out.map_or(String::new(), |o| {
                format!("  *sc1*kubectl*) cat <<'NICO_EOF'\n{o}\nNICO_EOF\n;;\n")
            });
            let reach = match self.reach {
                Reach::Always => "always",
                Reach::Never => "never",
                Reach::First => "first",
            };
            probe::write_script(
                &path,
                &format!(
                    "D='{state}'\n\
                     case \"$*\" in\n\
                     {sc1}  *kubectl*)\n\
                     \x20   case \"$*\" in\n\
                     \x20     *nico-pre:reach*)\n\
                     \x20       n=$(cat \"$D/count\" 2>/dev/null || echo 0)\n\
                     \x20       case \"$*\" in\n\
                     \x20         *'sleep 3'*)\n\
                     \x20           calls=$(( $(cat \"$D/calls\" 2>/dev/null || echo 0) + 1 )); echo $calls > \"$D/calls\"\n\
                     \x20           case '{reach}' in\n\
                     \x20             always) n=$((n+1));;\n\
                     \x20             first) [ \"$calls\" = 1 ] && n=$((n+1));;\n\
                     \x20           esac\n\
                     \x20           echo $n > \"$D/count\";;\n\
                     \x20       esac\n\
                     \x20       echo '@@nico-pre:pods@@'; printf '%s\\nstatus=0\\n' '{pods}'\n\
                     \x20       echo '@@nico-pre:reach@@'; echo $n;;\n\
                     \x20     *)\n\
                     \x20       macs=$(echo \"$*\" | {macs})\n\
                     \x20       echo '@@nico-pre:pods@@'; printf '%s\\nstatus=0\\n' '{pods}'\n\
                     \x20       for p in {pods}; do\n\
                     \x20         echo \"@@nico-pre:log:$p@@\"\n\
                     \x20         for m in $macs; do M=$(echo \"$m\" | tr a-f A-F); sed \"s/@MAC@/$M/\" <<'NICO_EOF'\n\
                     {log_line}\n\
                     NICO_EOF\n\
                     \x20         done\n\
                     \x20       done;;\n\
                     \x20   esac;;\n\
                     \x20 *python3*)\n\
                     \x20   echo \"$*\" | tr -d \"'\" | grep -o -E '(invalid-vendor|plain) 02:' | head -1 | cut -d' ' -f1 >> \"$D/modes\"\n\
                     \x20   {python}\n\
                     \x20   printf '\\n@nico-pre-exit={exit}@\\n' >&2\n\
                     \x20   exit 0;;\n\
                     esac\n\
                     printf '\\n@nico-pre-exit=0@\\n' >&2",
                    state = state.display(),
                    pods = self.pods,
                    log_line = self.log_line,
                    exit = self.python_exit,
                ),
            );
            (Runner::default().with_ssh_program(path), state)
        }
    }

    /// The modes of the sends the stand-in saw, in order.
    fn modes(state: &std::path::Path) -> Vec<String> {
        std::fs::read_to_string(state.join("modes"))
            .unwrap_or_default()
            .lines()
            .map(str::to_string)
            .collect()
    }

    const REFUSED: &str = "2026-12-10 22:29:08.865 ERROR [kea-dhcp4.carbide-rust/8.132602258047488] LOG_CARBIDE_GENERIC Carbide: crates/dhcp/src/discovery.rs:487:dhcp::discovery - Error getting info back from the machine discovery: mac=@MAC@ addr=192.0.2.1 err=unable to discover machine via Carbide: Status { code: Internal, message: \"Internal error: No network segment defined for relay addresses: [192.0.2.1]\", metadata: MetadataMap { headers: {} }, source: None } api_url=https://nico-api.nico-system.svc.cluster.local:1079";
    const TRANSPORT: &str = "2026-12-10 22:29:08.865 ERROR [kea-dhcp4.carbide-rust/8.132602258047488] LOG_CARBIDE_GENERIC Carbide: crates/dhcp/src/discovery.rs:487:dhcp::discovery - Error getting info back from the machine discovery: mac=@MAC@ addr=192.0.2.1 err=unable to discover machine via Carbide: transport error api_url=https://nico-api.nico-system.svc.cluster.local:1079";

    /// The whole check over the example, in its two steps. Every probe host's first packet leaves
    /// a new line and every second-step packet an API status: a pass, with the first step sent
    /// before the second. A transport error fails naming the probe host and the pod. No new line
    /// after the first packet fails naming the probe host and skips its second step. A first
    /// packet seen but no API line fails as an API the hook cannot reach. No DHCP pod fails; a
    /// controller that cannot run `kubectl` is passed over for the next; none that can, a probe
    /// host that sends too few packets, and one without `python3` are errors.
    #[test]
    fn the_check_runs_both_steps_from_each_probe_host() {
        let example = Example::new();
        example.with_ctx(|ctx| {
            let dir = tempfile::tempdir().unwrap();
            let run = |stand: Stand| {
                let (runner, state) = stand.build(dir.path());
                (check(ctx.sd, &runner), state)
            };

            let (outcome, state) = run(Stand::default());
            let outcome = outcome.unwrap();
            let Outcome::Pass(text) = outcome else {
                panic!("not a pass: {outcome:?}")
            };
            assert_eq!(
                text,
                "4 packets from 2 vantage points reached the DHCP server at 10.10.126.194 and its hook reached the API (pod/nico-dhcp-68b588d8dc-7gkt2: Internal Internal error: No network segment defined for relay addresses: [192.0.2.1]); logs read from sc1"
            );
            // The first step reaches every probe host before the second step starts.
            assert_eq!(
                modes(&state),
                ["invalid-vendor", "invalid-vendor", "plain", "plain"]
            );

            // The API cannot be reached: the DHCP server logged the packets, with a transport error.
            let (outcome, _) = run(Stand {
                log_line: TRANSPORT,
                ..Stand::default()
            });
            let Outcome::Fail { observed, fix } = outcome.unwrap() else {
                panic!("not a failure")
            };
            assert!(
                observed.starts_with("probeHosts.admin 10.10.60.250: the DHCP server received the packet (02:")
                    && observed.contains("its hook could not reach the API on pod/nico-dhcp-68b588d8dc-7gkt2: unable to discover machine via Carbide: transport error"),
                "{observed}"
            );
            assert!(fix.contains("toward nico-api"), "{fix}");

            // The first packet was seen, no line for the second step: the hook's API call hangs.
            let (outcome, state) = run(Stand {
                log_line: "",
                ..Stand::default()
            });
            let Outcome::Fail { observed, .. } = outcome.unwrap() else {
                panic!("not a failure")
            };
            assert!(
                observed.starts_with("probeHosts.admin 10.10.60.250: the DHCP server received the probe host's first packet, but its hook gave no answer from the API within 15 seconds for either packet (02:")
                    && observed.contains("it cannot reach the API; hosts.bmcProbeHost 10.10.250.20: the DHCP server received the probe host's first packet"),
                "{observed}"
            );
            assert_eq!(modes(&state).len(), 4);

            // No packet reached the server: both probe hosts are named, and no second step runs.
            let (outcome, state) = run(Stand {
                reach: Reach::Never,
                ..Stand::default()
            });
            let Outcome::Fail { observed, fix } = outcome.unwrap() else {
                panic!("not a failure")
            };
            assert_eq!(
                observed,
                "probeHosts.admin 10.10.60.250: its packet never reached the DHCP server (no new \"Invalid UTF-8 byte string for vendor_class\" line in the nico-dhcp log) sent to 10.10.126.194:67; hosts.bmcProbeHost 10.10.250.20: its packet never reached the DHCP server (no new \"Invalid UTF-8 byte string for vendor_class\" line in the nico-dhcp log) sent to 10.10.126.194:67"
            );
            assert!(fix.contains("and UDP 67"), "{fix}");
            assert_eq!(modes(&state), ["invalid-vendor", "invalid-vendor"]);

            // Only the first probe host's packet reached it: the other is named, and only the
            // first goes on to the second step.
            let (outcome, state) = run(Stand {
                reach: Reach::First,
                ..Stand::default()
            });
            let Outcome::Fail { observed, .. } = outcome.unwrap() else {
                panic!("not a failure")
            };
            assert!(
                observed.starts_with("hosts.bmcProbeHost 10.10.250.20: its packet never reached the DHCP server")
                    && !observed.contains("probeHosts.admin"),
                "{observed}"
            );
            assert_eq!(modes(&state), ["invalid-vendor", "invalid-vendor", "plain"]);

            // No DHCP pod at all.
            let (outcome, _) = run(Stand {
                pods: "",
                ..Stand::default()
            });
            let Outcome::Fail { observed, .. } = outcome.unwrap() else {
                panic!("not a failure")
            };
            assert!(observed.starts_with("no nico-dhcp pod in nico-system"), "{observed}");

            // `sc1` cannot list the pods, or prints nothing: `sc2` is asked and named.
            for sc1 in [
                "@@nico-pre:pods@@\nsh: 1: kubectl: not found\nstatus=127",
                "",
            ] {
                let (outcome, _) = run(Stand {
                    sc1_out: Some(sc1),
                    ..Stand::default()
                });
                let outcome = outcome.unwrap();
            let Outcome::Pass(text) = outcome else {
                panic!("not a pass: {outcome:?}")
            };
                assert!(text.ends_with("logs read from sc2"), "{text}");
            }

            // A probe host that sends only one of its two packets is an error.
            let (outcome, _) = run(Stand {
                one_mac: true,
                ..Stand::default()
            });
            let err = outcome.unwrap_err().to_string();
            assert!(err.contains("could not send the packets"), "{err}");

            // A probe host without `python3`.
            let (outcome, _) = run(Stand {
                python_out: Some("sh: 1: python3: not found"),
                python_exit: 127,
                ..Stand::default()
            });
            let err = outcome.unwrap_err().to_string();
            assert!(err.contains("`python3` is not installed there"), "{err}");

            // No controller can run `kubectl`: an error, not a pass.
            let broken = "@@nico-pre:pods@@\nsh: 1: kubectl: not found\nstatus=127";
            let (outcome, _) = run(Stand {
                sc1_out: Some(broken),
                pods: "",
                ..Stand::default()
            });
            // `sc1` fails and the others list no pod: a failure, not an error.
            assert!(matches!(outcome.unwrap(), Outcome::Fail { .. }));
            let script = "case \"$*\" in\n  *kubectl*) printf '@@nico-pre:pods@@\\nsh: 1: kubectl: not found\\nstatus=127\\n' ;;\nesac\nprintf '\\n@nico-pre-exit=0@\\n' >&2";
            probe::write_script(&dir.path().join("ssh"), script);
            let err = check(
                ctx.sd,
                &Runner::default().with_ssh_program(dir.path().join("ssh")),
            )
            .unwrap_err()
            .to_string();
            assert!(
                err.contains("sc1: cannot list the pods with kubectl: sh: 1: kubectl: not found")
                    && err.contains("sc3:"),
                "{err}"
            );
        });
    }

    /// The judgment over the two steps: both packets answered passes, one missing warns, both
    /// missing fails as an API the hook cannot reach, a failed API fails naming the pod, a probe
    /// host whose first packet was not seen fails naming it, and no pod fails.
    #[test]
    fn the_judgment_follows_the_log() {
        let sent = |vantage: &str, a: &str, b: &str| Sent {
            vantage: vantage.to_string(),
            macs: vec![a.to_string(), b.to_string()],
        };
        let sections = |lines: &[(&str, &str)]| {
            let mut text = String::from("@@nico-pre:pods@@\npod/nico-dhcp-x\nstatus=0\n");
            for (pod, log) in lines {
                text.push_str(&format!("@@nico-pre:log:{pod}@@\n{log}\n"));
            }
            Sections::parse(&text)
        };
        let line = |mac: &str, err: &str| {
            format!(
                "2026-12-10 22:29:08.865 ERROR [kea-dhcp4.carbide-rust/8.1] LOG_CARBIDE_GENERIC Carbide: crates/dhcp/src/discovery.rs:487:dhcp::discovery - Error getting info back from the machine discovery: mac={} addr=192.0.2.1 err={err} api_url=https://nico-api:1079",
                mac.to_ascii_uppercase()
            )
        };
        let refused = "unable to discover machine via Carbide: Status { code: Internal, message: \"No network segment\", metadata: MetadataMap { headers: {} } }";
        let vip: Ipv4Addr = "10.10.126.194".parse().unwrap();
        let (a, b, c, d) = (
            "02:00:00:00:00:01",
            "02:00:00:00:00:02",
            "02:00:00:00:00:03",
            "02:00:00:00:00:04",
        );
        let both = [sent("admin", a, b), sent("bmc", c, d)];
        let all_logged = format!(
            "{}\n{}\n{}\n{}",
            line(a, refused),
            line(b, refused),
            line(c, refused),
            line(d, refused)
        );
        let one_pod = |log: &str| sections(&[("pod/nico-dhcp-x", log)]);

        let out = judge(&both, &[], &one_pod(&all_logged), vip, "sc1");
        assert_eq!(
            out,
            Outcome::Pass("4 packets from 2 vantage points reached the DHCP server at 10.10.126.194 and its hook reached the API (pod/nico-dhcp-x: Internal No network segment); logs read from sc1".to_string())
        );

        // The bmc probe host's second packet has no answer: a lost datagram is possible.
        let partial = format!(
            "{}\n{}\n{}",
            line(a, refused),
            line(b, refused),
            line(c, refused)
        );
        let out = judge(&both, &[], &one_pod(&partial), vip, "sc1");
        assert!(
            matches!(&out, Outcome::Warn { observed, .. } if observed == "bmc: one packet (02:00:00:00:00:04) has no answer from the API in the nico-dhcp log"),
            "{out:?}"
        );

        // Neither packet of the bmc probe host has an answer: the API cannot be reached.
        let some = format!("{}\n{}", line(a, refused), line(b, refused));
        let out = judge(&both, &[], &one_pod(&some), vip, "sc1");
        assert!(
            matches!(&out, Outcome::Fail { observed, .. } if observed == "bmc: the DHCP server received the probe host's first packet, but its hook gave no answer from the API within 15 seconds for either packet (02:00:00:00:00:03, 02:00:00:00:00:04): it cannot reach the API"),
            "{out:?}"
        );

        // Two pods: a packet counts when either logged it.
        let out = judge(
            &both,
            &[],
            &sections(&[
                (
                    "pod/nico-dhcp-x",
                    &format!("{}\n{}", line(a, refused), line(b, refused)),
                ),
                (
                    "pod/nico-dhcp-y",
                    &format!("{}\n{}", line(c, refused), line(d, refused)),
                ),
            ]),
            vip,
            "sc1",
        );
        assert!(matches!(out, Outcome::Pass(_)), "{out:?}");

        // A hook that logged the packet but got no answer from the API.
        let transport = "unable to discover machine via Carbide: transport error";
        let bad = format!("{}\n{}", line(c, transport), line(d, refused));
        let ok = format!("{}\n{}", line(a, refused), line(b, refused));
        let out = judge(&both, &[], &one_pod(&format!("{ok}\n{bad}")), vip, "sc1");
        assert!(
            matches!(&out, Outcome::Fail { observed, .. } if observed == "bmc: the DHCP server received the packet (02:00:00:00:00:03) but its hook could not reach the API on pod/nico-dhcp-x: unable to discover machine via Carbide: transport error"),
            "{out:?}"
        );

        // A probe host whose first packet was not seen: named first, the other judged as usual.
        let admin_only = [sent("admin", a, b)];
        let out = judge(
            &admin_only,
            &["bmc".to_string()],
            &one_pod(&format!("{}\n{}", line(a, refused), line(b, refused))),
            vip,
            "sc1",
        );
        assert!(
            matches!(&out, Outcome::Fail { observed, .. } if observed == "bmc: its packet never reached the DHCP server (no new \"Invalid UTF-8 byte string for vendor_class\" line in the nico-dhcp log) sent to 10.10.126.194:67"),
            "{out:?}"
        );

        // No second step at all: nothing sent, every probe host unseen.
        let out = judge(
            &[],
            &["admin".to_string(), "bmc".to_string()],
            &Sections::default(),
            vip,
            "sc1",
        );
        assert!(
            matches!(&out, Outcome::Fail { observed, .. } if observed.starts_with("admin: its packet never reached") && observed.contains("; bmc: its packet never reached")),
            "{out:?}"
        );
    }

    /// With no probe host stated the check skips naming what is missing.
    #[test]
    fn no_probe_host_is_a_skip() {
        let example = Example::new();
        example.splice(
            "site-def.yaml",
            "  bmcProbeHost: 10.10.250.20",
            "  # no bmcProbeHost",
        );
        example.with_ctx(|ctx| {
            let mut text = std::fs::read_to_string(ctx.site_def_path).unwrap();
            let start = text.find("  probeHosts:").unwrap();
            let end = start + text[start..].find("  siteControllers:").unwrap();
            text.replace_range(start..end, "");
            let sd = crate::sitedef::parse(&text).unwrap();
            let outcome = check(&sd, &Runner::default()).unwrap();
            assert!(
                matches!(&outcome, Outcome::Skip(why) if why.contains("no hosts.probeHosts.admin")),
                "{outcome:?}"
            );
        });
    }
}
