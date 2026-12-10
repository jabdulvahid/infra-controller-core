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
//! and the server's Kea hook reaches the NICo API.
//!
//! Each probe host sends a few DHCPDISCOVERs to the DHCP VIP as a relay agent would: `giaddr` is
//! a TEST-NET address that no NICo segment has, so the hook calls the API, the API refuses the
//! request ("No network segment defined for relay addresses") and the hook drops it. Nothing is
//! allocated and no interface is created. Nothing comes back to the sender; the evidence is the
//! `nico-dhcp` pod's log, read with `kubectl` on a site controller: a line per packet, found by
//! its MAC, that carries the API's gRPC status. A status means the API answered; a transport, TLS
//! or timeout error means the DHCP pod cannot reach it; no line means the packet never reached
//! the server. The check is run from the probe hosts of the site definition, so it also shows
//! the path from each of them to the VIP over UDP 67.

use std::hash::{BuildHasher, Hasher, RandomState};
use std::net::{IpAddr, Ipv4Addr};
use std::time::{SystemTime, UNIX_EPOCH};

use eyre::eyre;

use super::frr::Sections;
use super::vantage::probe_hosts;
use crate::harness::{Ctx, Outcome};
use crate::probe::{self, Runner, Target};
use crate::sitedef::SiteDef;

/// The namespace Core is deployed in (`setup.sh`'s default).
const NAMESPACE: &str = "nico-system";
/// The relay address of the packets: TEST-NET-1, which no segment has.
const GIADDR: &str = "192.0.2.1";
/// Packets per probe host, each from its own MAC.
const PER_VANTAGE: usize = 2;
/// The DHCP server port.
const PORT: &str = "67";
/// Seconds the log read waits after the last packet, for the hook to log it.
const SETTLE: &str = "3";

/// The program a probe host runs: `python3 -c SENDER <server> <port> <giaddr> <mac>...`. One
/// DHCPDISCOVER per MAC, relayed (hops 1, `giaddr`, Option 82), from source port 67 when it can
/// be bound and from any port when not; it prints `sent <mac>` for each.
const SENDER: &str = r#"
import socket, struct, sys
server, port, giaddr, *macs = sys.argv[1:]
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
    body = opt(53, bytes([1])) + opt(55, bytes([1, 3, 6, 15, 42, 66, 67])) + opt(82, opt(1, b"nico-pre") + opt(2, b"nico-pre")) + bytes([255])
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

/// The script a site controller runs once the packets are sent: after a pause, the DHCP pods'
/// logs, cut to the lines that name one of the MACs, each pod under a `@@nico-pre:` line.
fn log_script(macs: &[String]) -> String {
    let pattern = macs.join("|");
    format!(
        "sleep {SETTLE}\n\
         out=$(kubectl -n {NAMESPACE} get pods -o name 2>&1); st=$?\n\
         echo '@@nico-pre:pods@@'; printf '%s\\nstatus=%s\\n' \"$out\" \"$st\"\n\
         [ \"$st\" = 0 ] || exit 0\n\
         for p in $(printf '%s\\n' \"$out\" | grep -E 'nico-dhcp|carbide-dhcp'); do\n\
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

/// One probe host's packets.
struct Sent {
    vantage: String,
    macs: Vec<String>,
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
    let mut sent: Vec<Sent> = Vec::new();
    let mut unreached = Vec::new();
    for v in &vantages {
        let macs = random_macs(PER_VANTAGE);
        let mut argv: Vec<&str> = vec!["python3", "-c", SENDER, &vip_text, PORT, GIADDR];
        argv.extend(macs.iter().map(String::as_str));
        let out = match runner.run(&v.target, &argv, None) {
            Ok(out) => out,
            Err(e) => {
                unreached.push(format!("{}: {e}", v.name));
                continue;
            }
        };
        if out.status == 127 {
            unreached.push(format!("{}: `python3` is not installed there", v.name));
            continue;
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
            unreached.push(format!("{}: could not send the packets ({why})", v.name));
            continue;
        }
        sent.push(Sent {
            vantage: v.name.clone(),
            macs: delivered,
        });
    }
    if !unreached.is_empty() {
        return Err(eyre!("could not send from {}", unreached.join("; ")));
    }
    let all: Vec<String> = sent.iter().flat_map(|s| s.macs.clone()).collect();
    let script = log_script(&all);
    let mut unread = Vec::new();
    let mut logs = None;
    for sc in controllers {
        let target = Target::Ssh(sc.host_name.clone());
        match super::kube::read(runner, &target, &script) {
            Ok(sections) => match super::kube::value(&sections, "pods") {
                Ok(_) => {
                    logs = Some((sc.host_name.as_str(), sections));
                    break;
                }
                Err(e) => unread.push(format!(
                    "{}: cannot list the pods with kubectl: {e}",
                    sc.host_name
                )),
            },
            Err(e) => unread.push(format!("{}: {e}", sc.host_name)),
        }
    }
    let Some((from, sections)) = logs else {
        return Err(eyre!(
            "could not read the DHCP pods' logs from {}",
            unread.join("; ")
        ));
    };
    Ok(judge(&sent, &sections, vip, from))
}

/// Judges what the DHCP pods' logs say about the packets `sent`.
fn judge(sent: &[Sent], sections: &Sections, vip: Ipv4Addr, from: &str) -> Outcome {
    let all: usize = sent.iter().map(|s| s.macs.len()).sum();
    let pods = sections
        .entries()
        .iter()
        .filter(|(l, _)| l.starts_with("log:"))
        .count();
    if pods == 0 {
        return Outcome::Fail {
            observed: format!("no nico-dhcp pod in {NAMESPACE} (read from {from})"),
            fix: "deploy Core (`setup.sh` phase 6) and run this again with the DHCP server up"
                .to_string(),
        };
    }
    let mut fails = Vec::new();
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
                "{}: no nico-dhcp pod logged either packet ({}) sent to {vip}:{PORT}",
                s.vantage,
                missing.join(", ")
            ));
        } else if !missing.is_empty() {
            warns.push(format!(
                "{}: one packet ({}) was not logged by any nico-dhcp pod",
                s.vantage,
                missing.join(", ")
            ));
        }
    }
    if !fails.is_empty() {
        return Outcome::Fail {
            observed: fails.join("; "),
            fix: format!(
                "for a hook that cannot reach the API: the nico-dhcp pod's DNS, route, network policy or certificate toward nico-api; \
                 for a packet that never arrived: the route from that probe host to {vip} and UDP 67 (`fabric.vip.return-path`), and that nico-dhcp is running"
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

    /// The log script holds the MACs it greps for, the namespace and the pod pattern.
    #[test]
    fn the_log_script_is_what_the_check_means() {
        let s = log_script(&[
            "02:aa:bb:cc:dd:ee".to_string(),
            "02:11:22:33:44:55".to_string(),
        ]);
        for want in [
            "kubectl -n nico-system get pods -o name",
            "grep -E 'nico-dhcp|carbide-dhcp'",
            "kubectl -n nico-system logs \"$p\" --since=5m 2>&1 | grep -i -E '02:aa:bb:cc:dd:ee|02:11:22:33:44:55'",
            "sleep 3",
        ] {
            assert!(s.contains(want), "{want}: {s}");
        }
    }

    /// The program run here against a local socket: one DISCOVER per MAC, relayed with the relay
    /// address and Option 82, and `sent <mac>` printed for each. Skipped where `python3` is not.
    #[test]
    fn the_sender_builds_relayed_discovers() {
        if std::process::Command::new("python3")
            .arg("--version")
            .output()
            .is_err()
        {
            return;
        }
        let socket = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        socket
            .set_read_timeout(Some(std::time::Duration::from_secs(10)))
            .unwrap();
        let port = socket.local_addr().unwrap().port().to_string();
        let macs = ["02:aa:bb:cc:dd:ee", "02:11:22:33:44:55"];
        let out = std::process::Command::new("python3")
            .args(["-c", SENDER, "127.0.0.1", &port, GIADDR])
            .args(macs)
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&out.stdout).to_string();
        assert_eq!(
            text,
            "sent 02:aa:bb:cc:dd:ee\nsent 02:11:22:33:44:55\n",
            "{}",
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
            // Option 82 with circuit id and remote id, then the end option.
            let tail = [
                82u8, 20, 1, 8, b'n', b'i', b'c', b'o', b'-', b'p', b'r', b'e', 2, 8, b'n', b'i',
                b'c', b'o', b'-', b'p', b'r', b'e', 255,
            ];
            assert!(opts.ends_with(&tail), "{opts:?}");
        }
    }

    /// A stand-in `ssh` for the whole check: the sender prints `sent <mac>` for each MAC in its
    /// arguments; a controller read prints the DHCP pods' log, one line per MAC in the
    /// arguments, built from `log_line` (its `@MAC@` is the MAC upper-cased, as the log prints
    /// it). `log_line` empty prints no log lines; `sc1_out`, when given, is what `sc1` prints for
    /// the read.
    fn site(
        dir: &std::path::Path,
        python_out: Option<&str>,
        sc1_out: Option<&str>,
        pods: &str,
        log_line: &str,
    ) -> Runner {
        let path = dir.join("ssh");
        let python = python_out.map_or(
            "echo \"$*\" | grep -o -E '02(:[0-9a-f]{2}){5}' | sort -u | while read m; do echo \"sent $m\"; done".to_string(),
            |o| format!("cat <<'NICO_EOF'\n{o}\nNICO_EOF"),
        );
        let sc1 = sc1_out.map_or(String::new(), |o| {
            format!("  *sc1*kubectl*) cat <<'NICO_EOF'\n{o}\nNICO_EOF\n;;\n")
        });
        probe::write_script(
            &path,
            &format!(
                "case \"$*\" in\n{sc1}  *kubectl*)\n    macs=$(echo \"$*\" | grep -o -E '02(:[0-9a-f]{{2}}){{5}}' | sort -u)\n    echo '@@nico-pre:pods@@'; printf '%s\\nstatus=0\\n' '{pods}'\n    for p in {pods_list}; do\n      echo \"@@nico-pre:log:$p@@\"\n      for m in $macs; do M=$(echo \"$m\" | tr a-f A-F); sed \"s/@MAC@/$M/\" <<'NICO_EOF'\n{log_line}\nNICO_EOF\n      done\n    done ;;\n  *python3*)\n    {python} ;;\nesac\nprintf '\\n@nico-pre-exit=0@\\n' >&2",
                pods_list = pods,
            ),
        );
        Runner::default().with_ssh_program(path)
    }

    const REFUSED: &str = "2026-12-10 22:29:08.865 ERROR [kea-dhcp4.carbide-rust/8.132602258047488] LOG_CARBIDE_GENERIC Carbide: crates/dhcp/src/discovery.rs:487:dhcp::discovery - Error getting info back from the machine discovery: mac=@MAC@ addr=192.0.2.1 err=unable to discover machine via Carbide: Status { code: Internal, message: \"Internal error: No network segment defined for relay addresses: [192.0.2.1]\", metadata: MetadataMap { headers: {} }, source: None } api_url=https://nico-api.nico-system.svc.cluster.local:1079";
    const TRANSPORT: &str = "2026-12-10 22:29:08.865 ERROR [kea-dhcp4.carbide-rust/8.132602258047488] LOG_CARBIDE_GENERIC Carbide: crates/dhcp/src/discovery.rs:487:dhcp::discovery - Error getting info back from the machine discovery: mac=@MAC@ addr=192.0.2.1 err=unable to discover machine via Carbide: transport error api_url=https://nico-api.nico-system.svc.cluster.local:1079";

    /// The whole check over the example: every packet's log line says the API refused the relay
    /// address, so it passes; a transport error fails naming the probe host and the pod; no log
    /// lines fail naming the probe host and the VIP; no DHCP pod fails; a controller that
    /// cannot run `kubectl` is passed over for the next; none that can is an error; a probe host
    /// without `python3` is an error.
    #[test]
    fn the_check_sends_from_each_probe_host_and_reads_the_log() {
        let example = Example::new();
        example.with_ctx(|ctx| {
            let dir = tempfile::tempdir().unwrap();
            let pod = "pod/nico-dhcp-68b588d8dc-7gkt2";

            let outcome = check(ctx.sd, &site(dir.path(), None, None, pod, REFUSED)).unwrap();
            let Outcome::Pass(text) = &outcome else {
                panic!("{outcome:?}")
            };
            assert_eq!(
                text,
                "4 packets from 2 vantage points reached the DHCP server at 10.10.126.194 and its hook reached the API (pod/nico-dhcp-68b588d8dc-7gkt2: Internal Internal error: No network segment defined for relay addresses: [192.0.2.1]); logs read from sc1"
            );

            let outcome = check(ctx.sd, &site(dir.path(), None, None, pod, TRANSPORT)).unwrap();
            let Outcome::Fail { observed, fix } = &outcome else {
                panic!("{outcome:?}")
            };
            assert!(
                observed.starts_with("probeHosts.admin 10.10.60.250: the DHCP server received the packet (02:")
                    && observed.contains("its hook could not reach the API on pod/nico-dhcp-68b588d8dc-7gkt2: unable to discover machine via Carbide: transport error"),
                "{observed}"
            );
            assert!(fix.contains("toward nico-api"), "{fix}");

            // No log line for any packet: they never arrived.
            let outcome = check(ctx.sd, &site(dir.path(), None, None, pod, "")).unwrap();
            let Outcome::Fail { observed, .. } = &outcome else {
                panic!("{outcome:?}")
            };
            assert!(
                observed.starts_with("probeHosts.admin 10.10.60.250: no nico-dhcp pod logged either packet (02:")
                    && observed.contains("sent to 10.10.126.")
                    && observed.contains("; hosts.bmcProbeHost 10.10.250.20: no nico-dhcp pod logged"),
                "{observed}"
            );

            // No DHCP pod at all.
            let outcome = check(ctx.sd, &site(dir.path(), None, None, "", REFUSED)).unwrap();
            let Outcome::Fail { observed, .. } = &outcome else {
                panic!("{outcome:?}")
            };
            assert!(observed.starts_with("no nico-dhcp pod in nico-system"), "{observed}");

            // `sc1` cannot list the pods: `sc2` is asked, and named.
            let broken = "@@nico-pre:pods@@\nsh: 1: kubectl: not found\nstatus=127";
            let outcome =
                check(ctx.sd, &site(dir.path(), None, Some(broken), pod, REFUSED)).unwrap();
            let Outcome::Pass(text) = &outcome else {
                panic!("{outcome:?}")
            };
            assert!(text.ends_with("logs read from sc2"), "{text}");

            // `sc1` prints nothing at all: the same, `sc2` is asked.
            let outcome = check(ctx.sd, &site(dir.path(), None, Some(""), pod, REFUSED)).unwrap();
            let Outcome::Pass(text) = &outcome else {
                panic!("{outcome:?}")
            };
            assert!(text.ends_with("logs read from sc2"), "{text}");

            // A probe host that sends only one of its two packets is an error.
            let one = "case \"$*\" in\n  *python3*) echo \"$*\" | grep -o -E '02(:[0-9a-f]{2}){5}' | sort -u | head -1 | while read m; do echo \"sent $m\"; done ;;\nesac\nprintf '\\n@nico-pre-exit=0@\\n' >&2";
            probe::write_script(&dir.path().join("ssh"), one);
            let err = check(
                ctx.sd,
                &Runner::default().with_ssh_program(dir.path().join("ssh")),
            )
            .unwrap_err()
            .to_string();
            assert!(err.contains("could not send the packets"), "{err}");

            // No controller can: an error, not a pass.
            let broken_everywhere = "case \"$*\" in\n  *kubectl*) printf '@@nico-pre:pods@@\\nsh: 1: kubectl: not found\\nstatus=127\\n' ;;\n  *) echo \"$*\" | grep -o -E '02(:[0-9a-f]{2}){5}' | sort -u | while read m; do echo \"sent $m\"; done ;;\nesac\nprintf '\\n@nico-pre-exit=0@\\n' >&2";
            probe::write_script(&dir.path().join("ssh"), broken_everywhere);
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

            // A probe host without `python3`.
            probe::write_script(
                &dir.path().join("ssh"),
                "echo 'sh: 1: python3: not found' >&2; printf '\\n@nico-pre-exit=127@\\n' >&2",
            );
            let err = check(
                ctx.sd,
                &Runner::default().with_ssh_program(dir.path().join("ssh")),
            )
            .unwrap_err()
            .to_string();
            assert!(err.contains("`python3` is not installed there"), "{err}");
        });
    }

    /// The judgment over the pods' logs: both packets answered passes, one missing warns, both
    /// missing fails naming the probe host, a failed API fails naming the pod, and no pod fails.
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

        let out = judge(
            &both,
            &sections(&[("pod/nico-dhcp-x", &all_logged)]),
            vip,
            "sc1",
        );
        assert_eq!(
            out,
            Outcome::Pass("4 packets from 2 vantage points reached the DHCP server at 10.10.126.194 and its hook reached the API (pod/nico-dhcp-x: Internal No network segment); logs read from sc1".to_string())
        );

        // The second pod of the bmc probe host logged one packet only.
        let partial = format!(
            "{}\n{}\n{}",
            line(a, refused),
            line(b, refused),
            line(c, refused)
        );
        let out = judge(
            &both,
            &sections(&[("pod/nico-dhcp-x", &partial)]),
            vip,
            "sc1",
        );
        assert!(
            matches!(&out, Outcome::Warn { observed, .. } if observed == "bmc: one packet (02:00:00:00:00:04) was not logged by any nico-dhcp pod"),
            "{out:?}"
        );

        // Neither packet of the bmc probe host was logged.
        let some = format!("{}\n{}", line(a, refused), line(b, refused));
        let out = judge(&both, &sections(&[("pod/nico-dhcp-x", &some)]), vip, "sc1");
        assert!(
            matches!(&out, Outcome::Fail { observed, .. } if observed == "bmc: no nico-dhcp pod logged either packet (02:00:00:00:00:03, 02:00:00:00:00:04) sent to 10.10.126.194:67"),
            "{out:?}"
        );

        // Two pods: a packet counts when either logged it.
        let out = judge(
            &both,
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
        let out = judge(
            &both,
            &sections(&[("pod/nico-dhcp-x", &format!("{ok}\n{bad}"))]),
            vip,
            "sc1",
        );
        assert!(
            matches!(&out, Outcome::Fail { observed, .. } if observed == "bmc: the DHCP server received the packet (02:00:00:00:00:03) but its hook could not reach the API on pod/nico-dhcp-x: unable to discover machine via Carbide: transport error"),
            "{out:?}"
        );

        // No DHCP pod.
        let out = judge(
            &both,
            &Sections::parse("@@nico-pre:pods@@\n\nstatus=0\n"),
            vip,
            "sc1",
        );
        assert!(
            matches!(&out, Outcome::Fail { observed, .. } if observed == "no nico-dhcp pod in nico-system (read from sc1)"),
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
