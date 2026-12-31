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

//! `fabric.underlay.mtu`: the fabric carries, between tunnel endpoints, a host's largest packet
//! with the 50 bytes VXLAN adds to it.
//!
//! A DPU wraps each packet of its host in VXLAN, so the fabric has to carry the host's MTU plus
//! that overhead. This cannot be tested from a site controller above its own MTU: the host
//! refuses to send the packet. The DPU can, since its uplinks carry 9216 bytes. The check runs
//! `ping` inside the HBN container of each control-plane DPU, from the DPU's own tunnel address,
//! with fragmentation forbidden, to each remote tunnel endpoint the DPU knows.
//!
//! Two sizes are sent. `network.siteControllerMtuSize` plus 50 is what the control plane itself
//! needs, and a drop there fails. The largest segment MTU plus 50 is what managed hosts need
//! between their own DPUs: from a control-plane DPU that is a sample of the fabric, not a proof,
//! so a drop there is a warning. An endpoint that does not answer a small packet does not
//! answer `ping` and is not measured.

use std::time::Duration;

use eyre::eyre;

use super::frr;
use crate::harness::{Ctx, Outcome};
use crate::probe::{self, Runner};
use crate::sitedef::SiteDef;

/// The bytes VXLAN adds to a packet over an IPv4 underlay: the outer IP, UDP and VXLAN headers
/// and the inner Ethernet header.
const VXLAN_OVERHEAD: u32 = 50;
/// The IP and ICMP headers of an echo request, which `ping -s` does not count.
const ECHO_HEADERS: u32 = 28;
/// The most endpoints one DPU is asked about.
const LIMIT: usize = 32;
/// Seconds allowed for one endpoint: up to three packets, one second each when not answered.
const SECONDS_PER_ENDPOINT: u64 = 3;

const FIX_CONTROL: &str = "the MTU of the switch ports on the path between the tunnel endpoints \
                           named: the fabric must carry the site controller's MTU plus the 50 \
                           bytes VXLAN adds";
const FIX_UPLINK: &str = "the MTU of the DPU's own uplinks, which `fabric.dpu.mtu` reads";
const FIX_SEGMENT: &str = "the MTU of the switch ports on those paths, when managed hosts are to \
                           use the MTU of their segment: their DPUs add 50 bytes to every packet";
const FIX_SILENT: &str = "allow ICMP echo between tunnel endpoints, or accept that the fabric's \
                          MTU is not measured from that DPU";

pub(super) fn run(ctx: &Ctx) -> eyre::Result<Outcome> {
    let control_plane_dpu = !ctx.decided("dpu-in-the-site-controllers", "no DPU");
    check(ctx.sd, control_plane_dpu, &probe::shared())
}

/// The two packet sizes: the site controller's MTU with the overhead, and the largest segment
/// MTU (at most `pathMtu`) with the overhead, when that is larger.
fn sizes(sd: &SiteDef) -> (u32, Option<u32>) {
    let n = &sd.network;
    let segments = &n.segments;
    let largest = std::iter::once(segments.admin.mtu)
        .chain(segments.control_plane_oob.iter().map(|s| s.mtu))
        .chain(segments.managed_host_bmc.iter().map(|s| s.mtu))
        .chain(segments.host_inband.iter().map(|s| s.mtu))
        .max()
        .unwrap_or(0)
        .min(n.path_mtu);
    let control = n.site_controller_mtu_size + VXLAN_OVERHEAD;
    let segment = largest + VXLAN_OVERHEAD;
    (control, (segment > control).then_some(segment))
}

/// The command run in the HBN container: the DPU's tunnel address (the `local` of its VXLAN
/// interface), how many remote endpoints its forwarding table names, and for the first
/// [`LIMIT`] of them whether a small packet, one of `control` bytes and one of `segment` bytes
/// are answered. A size is sent only when the one before it was answered.
fn command(control: u32, segment: Option<u32>) -> String {
    let (control, segment) = (
        control - ECHO_HEADERS,
        segment.map_or(0, |s| s - ECHO_HEADERS),
    );
    format!(
        r#"sh -c 'l=$(ip -d link show type vxlan 2>/dev/null | grep -o "local [0-9.]*" | head -n 1 | cut -d" " -f2)
echo "local $l"
e=$(bridge fdb show 2>/dev/null | grep -o "dst [0-9.]*" | cut -d" " -f2 | sort -u)
echo "known $(printf "%s\n" "$e" | grep -c .)"
[ -n "$l" ] || exit 0
p() {{ o=$(ping -M do -s "$1" -c 1 -W 1 -I "$l" "$2" 2>&1); case "$o" in *"bytes from"*) echo ok;; *"local error"*) echo local;; *) echo no;; esac; }}
for t in $(printf "%s\n" "$e" | head -n {LIMIT}); do
s=$(p 100 "$t"); a=-; b=-
if [ "$s" = ok ]; then a=$(p {control} "$t"); fi
if [ "$a" = ok ] && [ {segment} -gt 0 ]; then b=$(p {segment} "$t"); fi
echo "endpoint $t $s $a $b"
done'"#
    )
}

/// What one packet to an endpoint did.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Reply {
    Answered,
    /// Not answered.
    Dropped,
    /// The DPU could not send it: its own uplink carries less.
    TooLargeHere,
    /// The packet was not sent.
    NotAsked,
}

impl Reply {
    fn read(word: &str) -> Reply {
        match word {
            "ok" => Reply::Answered,
            "no" => Reply::Dropped,
            "local" => Reply::TooLargeHere,
            _ => Reply::NotAsked,
        }
    }
}

/// One remote tunnel endpoint and what each packet to it did: the small one, the site
/// controller's size and the segment's size.
#[derive(Debug, PartialEq)]
struct Endpoint {
    address: String,
    small: Reply,
    control: Reply,
    segment: Reply,
}

/// What a DPU said: its tunnel address, how many endpoints it knows, and for each one asked the
/// small packet, the control-plane size and the segment size.
#[derive(Debug, PartialEq)]
struct Read {
    local: String,
    known: usize,
    endpoints: Vec<Endpoint>,
}

fn read(text: &str) -> Result<Read, String> {
    let mut out = Read {
        local: String::new(),
        known: 0,
        endpoints: Vec::new(),
    };
    for line in text.lines() {
        let words: Vec<&str> = line.split_whitespace().collect();
        match words.as_slice() {
            ["local", address] => out.local = address.to_string(),
            ["known", n] => out.known = n.parse().unwrap_or(0),
            ["endpoint", address, small, control, segment] => out.endpoints.push(Endpoint {
                address: address.to_string(),
                small: Reply::read(small),
                control: Reply::read(control),
                segment: Reply::read(segment),
            }),
            _ => {}
        }
    }
    if out.local.is_empty() {
        return Err("HBN has no VXLAN interface with an IPv4 local address".to_string());
    }
    Ok(out)
}

/// A finding about one DPU: whether it blocks, what was seen, and what to do. One finding has
/// no semicolon: the report splits a result there.
struct Finding {
    blocks: bool,
    observed: String,
    fix: &'static str,
}

/// The findings of one DPU, or the sentence for a pass.
fn judge(
    label: &str,
    got: &Read,
    control: u32,
    segment: Option<u32>,
) -> Result<String, Vec<Finding>> {
    let from = format!("{label} (from {})", got.local);
    let named = |pick: &dyn Fn(&Endpoint) -> bool| -> Vec<&str> {
        got.endpoints
            .iter()
            .filter(|e| pick(e))
            .map(|e| e.address.as_str())
            .collect()
    };
    let answering = named(&|e| e.small == Reply::Answered);
    let mut findings = Vec::new();
    if answering.is_empty() {
        let why = if got.endpoints.is_empty() {
            "it knows no remote tunnel endpoint".to_string()
        } else {
            format!(
                "none of the {} tunnel endpoints asked answers a small packet",
                got.endpoints.len()
            )
        };
        return Err(vec![Finding {
            blocks: false,
            observed: format!("{from}: {why}, so the fabric's MTU was not measured"),
            fix: FIX_SILENT,
        }]);
    }
    let here = named(&|e| e.control == Reply::TooLargeHere || e.segment == Reply::TooLargeHere);
    if !here.is_empty() {
        findings.push(Finding {
            blocks: true,
            observed: format!(
                "{from}: the DPU itself cannot send a packet of the size asked, its uplink \
                 carries less"
            ),
            fix: FIX_UPLINK,
        });
    }
    let dropped = named(&|e| e.control == Reply::Dropped);
    if !dropped.is_empty() {
        findings.push(Finding {
            blocks: true,
            observed: format!(
                "{from}: a packet of {control} bytes (`siteControllerMtuSize` plus \
                 {VXLAN_OVERHEAD}) is not answered by {}, which {} a small one",
                dropped.join(", "),
                if dropped.len() == 1 {
                    "answers"
                } else {
                    "answer"
                }
            ),
            fix: FIX_CONTROL,
        });
    }
    if let Some(segment) = segment {
        let dropped = named(&|e| e.segment == Reply::Dropped);
        if !dropped.is_empty() {
            findings.push(Finding {
                blocks: false,
                observed: format!(
                    "{from}: a packet of {segment} bytes (the largest segment MTU plus \
                     {VXLAN_OVERHEAD}) is not answered by {}, which {} {control} bytes",
                    dropped.join(", "),
                    if dropped.len() == 1 {
                        "answers"
                    } else {
                        "answer"
                    }
                ),
                fix: FIX_SEGMENT,
            });
        }
    }
    if !findings.is_empty() {
        return Err(findings);
    }
    let silent = got.endpoints.len() - answering.len();
    let mut text = format!(
        "{from}: {} of {} tunnel endpoints answer and carry {} bytes",
        answering.len(),
        got.endpoints.len(),
        segment.unwrap_or(control)
    );
    if silent > 0 {
        text.push_str(&format!(
            ", {silent} {} not answer ping",
            if silent == 1 { "does" } else { "do" }
        ));
    }
    if got.known > got.endpoints.len() {
        text.push_str(&format!(
            ", {} more known and not asked",
            got.known - got.endpoints.len()
        ));
    }
    Ok(text)
}

fn check(sd: &SiteDef, control_plane_dpu: bool, runner: &Runner) -> eyre::Result<Outcome> {
    if !control_plane_dpu {
        return Ok(Outcome::Skip(
            "no DPU: the site controllers have no control-plane DPU".to_string(),
        ));
    }
    let dpus = frr::dpus(sd);
    if dpus.read.is_empty() {
        return Ok(Outcome::Skip(format!(
            "no site controller states dpuSsh{}",
            frr::deferred_note(&dpus.deferred)
        )));
    }
    let (control, segment) = sizes(sd);
    let command = command(control, segment);
    // Every endpoint that does not answer costs its packets' wait.
    let patient = runner
        .clone()
        .with_timeout(runner.timeout().max(Duration::from_secs(
            30 + SECONDS_PER_ENDPOINT * LIMIT as u64,
        )));
    let (mut findings, mut unread, mut held) = (Vec::new(), Vec::new(), Vec::new());
    for dpu in &dpus.read {
        let label = format!("the DPU of {}", dpu.controller.host_name);
        let got = frr::read_hbn(&patient, &dpu.target, &[("underlay", &command)])
            .and_then(|sections| read(sections.get("underlay").unwrap_or_default()));
        match got {
            Err(e) => unread.push(format!("{label}: {e}")),
            Ok(got) => match judge(&label, &got, control, segment) {
                Ok(text) => held.push(text),
                Err(found) => findings.extend(found),
            },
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

    /// The example with its site controllers at 1500, as a site whose segments are at 9000:
    /// the two sizes differ.
    fn two_sizes() -> Example {
        let example = Example::new();
        example.splice(
            "site-def.yaml",
            "siteControllerMtuSize: 9000",
            "siteControllerMtuSize: 1500",
        );
        example
    }

    /// The sizes are the site controller's MTU and the largest segment MTU, each with the
    /// overhead; with both at 9000 one size is sent. The command sends them as `ping` counts
    /// them, without the echo's own headers.
    #[test]
    fn the_sizes_come_from_the_site_definition() {
        two_sizes().with_ctx(|ctx| {
            assert_eq!(sizes(ctx.sd), (1550, Some(9050)));
            let command = command(1550, Some(9050));
            assert!(command.contains("a=$(p 1522 \"$t\")"), "{command}");
            assert!(command.contains("b=$(p 9022 \"$t\")"), "{command}");
            assert!(command.contains("head -n 32"), "{command}");
            // The command goes inside single quotes on the DPU: it has none of its own.
            assert_eq!(command.matches('\'').count(), 2, "{command}");
        });
        Example::new().with_ctx(|ctx| {
            assert_eq!(sizes(ctx.sd), (9050, None));
            assert!(command(9050, None).contains("[ 0 -gt 0 ]"));
        });
    }

    /// What a DPU prints for the command.
    fn printed(local: &str, known: usize, endpoints: &[&str]) -> String {
        let lines: String = endpoints
            .iter()
            .map(|e| format!("endpoint {e}\n"))
            .collect();
        format!("@@nico-pre:underlay@@\nlocal {local}\nknown {known}\n{lines}")
    }

    /// A stand-in `ssh`: each DPU prints what `by_address` gives for its address, and any other
    /// two endpoints that carry everything.
    fn site(dir: &std::path::Path, by_address: &[(&str, String)]) -> Runner {
        let path = dir.join("ssh");
        let case = |pattern: &str, out: &str| {
            format!("{pattern}) cat <<'NICO_EOF'\n{out}\nNICO_EOF\n;;\n")
        };
        let cases: String = by_address
            .iter()
            .map(|(address, out)| case(&format!("*@{address}*"), out))
            .collect();
        let healthy = printed(
            "10.10.105.9",
            2,
            &["10.10.102.1 ok ok ok", "10.10.102.2 ok ok ok"],
        );
        probe::write_script(
            &path,
            &format!(
                "case \"$*\" in\n{cases}{}esac\nprintf '\\n@nico-pre-exit=0@\\n' >&2",
                case("*", &healthy)
            ),
        );
        Runner::default().with_ssh_program(path)
    }

    /// Endpoints that carry both sizes pass, with those that do not answer `ping` and those
    /// not asked counted. A drop at the site controller's size fails; a drop at the segment's
    /// size alone is a warning and comes after a failure; a DPU that cannot send the size is
    /// told apart; a DPU whose endpoints are all silent is a warning.
    #[test]
    fn each_tunnel_endpoint_is_asked_at_both_sizes() {
        two_sizes().with_ctx(|ctx| {
            let dir = tempfile::tempdir().unwrap();
            let first = printed(
                "10.10.105.1",
                40,
                &[
                    "10.10.102.1 ok ok ok",
                    "10.10.102.2 no - -",
                    "10.10.102.3 ok ok ok",
                ],
            );
            let Outcome::Pass(text) =
                check(ctx.sd, true, &site(dir.path(), &[("10.10.248.55", first)])).unwrap()
            else {
                panic!("not a pass")
            };
            assert_eq!(
                text,
                "the DPU of sc1 (from 10.10.105.1): 2 of 3 tunnel endpoints answer and carry \
                 9050 bytes, 1 does not answer ping, 37 more known and not asked; the DPU of sc2 \
                 (from 10.10.105.9): 2 of 2 tunnel endpoints answer and carry 9050 bytes; the \
                 DPU of sc3 (from 10.10.105.9): 2 of 2 tunnel endpoints answer and carry 9050 \
                 bytes"
            );

            let changed = [
                (
                    "10.10.248.55",
                    printed(
                        "10.10.105.1",
                        2,
                        &["10.10.102.1 ok ok no", "10.10.102.2 ok ok no"],
                    ),
                ),
                (
                    "10.10.248.56",
                    printed(
                        "10.10.105.2",
                        2,
                        &["10.10.102.1 ok no -", "10.10.102.2 ok ok ok"],
                    ),
                ),
                (
                    "10.10.248.57",
                    printed("10.10.105.3", 1, &["10.10.102.1 ok local -"]),
                ),
            ];
            let Outcome::Fail { observed, fix } =
                check(ctx.sd, true, &site(dir.path(), &changed)).unwrap()
            else {
                panic!("not a failure")
            };
            assert_eq!(
                observed,
                "the DPU of sc2 (from 10.10.105.2): a packet of 1550 bytes \
                 (`siteControllerMtuSize` plus 50) is not answered by 10.10.102.1, which \
                 answers a small one; the DPU of sc3 (from 10.10.105.3): the DPU itself cannot \
                 send a packet of the size asked, its uplink carries less; the DPU of sc1 \
                 (from 10.10.105.1): a packet of 9050 bytes (the largest segment MTU plus 50) \
                 is not answered by 10.10.102.1, 10.10.102.2, which answer 1550 bytes"
            );
            assert!(
                fix.starts_with("the MTU of the switch ports on the path between")
                    && fix.contains("`fabric.dpu.mtu`"),
                "{fix}"
            );

            let silent = [(
                "10.10.248.55",
                printed(
                    "10.10.105.1",
                    2,
                    &["10.10.102.1 no - -", "10.10.102.2 no - -"],
                ),
            )];
            let Outcome::Warn { observed, fix } =
                check(ctx.sd, true, &site(dir.path(), &silent)).unwrap()
            else {
                panic!("not a warning")
            };
            assert_eq!(
                observed,
                "the DPU of sc1 (from 10.10.105.1): none of the 2 tunnel endpoints asked \
                 answers a small packet, so the fabric's MTU was not measured"
            );
            assert!(fix.starts_with("allow ICMP echo"), "{fix}");
        });
    }

    /// With the site controllers and the segments at one MTU, one size is sent and named.
    #[test]
    fn one_size_when_the_two_are_equal() {
        Example::new().with_ctx(|ctx| {
            let dir = tempfile::tempdir().unwrap();
            let all = printed("10.10.105.1", 1, &["10.10.102.1 ok ok -"]);
            let by: Vec<(&str, String)> = ["10.10.248.55", "10.10.248.56", "10.10.248.57"]
                .iter()
                .map(|a| (*a, all.clone()))
                .collect();
            let Outcome::Pass(text) = check(ctx.sd, true, &site(dir.path(), &by)).unwrap() else {
                panic!("not a pass")
            };
            assert!(
                text.starts_with(
                    "the DPU of sc1 (from 10.10.105.1): 1 of 1 tunnel endpoints answer and \
                     carry 9050 bytes;"
                ),
                "{text}"
            );
        });
    }

    /// With no DPU the check does not apply. A DPU that prints nothing, or whose HBN names no
    /// tunnel address, is an error alone, and is named beside a finding.
    #[test]
    fn what_cannot_be_asked_is_said() {
        two_sizes().with_ctx(|ctx| {
            let dir = tempfile::tempdir().unwrap();
            let outcome = check(ctx.sd, false, &site(dir.path(), &[])).unwrap();
            assert!(matches!(&outcome, Outcome::Skip(why) if why.starts_with("no DPU")));

            let no_address = [("10.10.248.55", printed("", 0, &[]))];
            let err = check(ctx.sd, true, &site(dir.path(), &no_address))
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
                    printed("10.10.105.2", 1, &["10.10.102.1 ok no -"]),
                ),
            ];
            let Outcome::Fail { observed, .. } =
                check(ctx.sd, true, &site(dir.path(), &both)).unwrap()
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
