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

//! `fabric.dns.forge-names`: on an installed site, the built-in unbound answers every `.forge`
//! name with the address the site definition gives it.
//!
//! The machines take the unbound VIP as their resolver from DHCP, and a host's network boot
//! needs the names: iPXE fetches Scout from `carbide-pxe.forge`, Scout calls `carbide-api.forge`
//! and its loader fetches the root filesystem from `carbide-static-pxe.forge`. The records
//! exist only once `setup.sh` has deployed unbound with Core, so the check belongs to the scope
//! `core-installed`. With `External DNS` the records exist before the installation and
//! `fabric.dns.resolution` asks for them.
//!
//! One `dig` script runs on the first site controller over SSH, against the unbound VIP: the
//! control plane's view. The script, its deadline and the reading of the answers are those of
//! `fabric.dns.resolution`.

use std::collections::BTreeSet;
use std::net::IpAddr;

use eyre::eyre;

use super::super::vantage::vantages;
use super::{Expect, Query, Reply, V6, Verdict, judge, lookup_runner, merge, parse_dig, script};
use crate::harness::{Ctx, Outcome};
use crate::probe::{self, Runner};
use crate::sitedef::SiteDef;

/// What a `.forge` name answers to.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Vip {
    Api,
    Pxe,
    /// The PXE VIP, or the site's own asset server.
    StaticPxe,
    /// The NTP VIPs, or the site's own NTP servers.
    Ntp,
    Unbound,
}

/// The `.forge` names the built-in unbound serves: the list `config.helm-prereqs.rules` checks
/// its values for.
const NAMES: [(&str, Vip); 8] = [
    ("carbide-api.forge", Vip::Api),
    ("nico-api.forge", Vip::Api),
    ("carbide-pxe.forge", Vip::Pxe),
    ("nico-pxe.forge", Vip::Pxe),
    ("carbide-static-pxe.forge", Vip::StaticPxe),
    ("carbide-ntp.forge", Vip::Ntp),
    ("nico-ntp.forge", Vip::Ntp),
    ("unbound.forge", Vip::Unbound),
];

pub(in crate::checklists::fabric) fn run(ctx: &Ctx) -> eyre::Result<Outcome> {
    let external_dns = ctx.decided("recursive-resolver-for-managed-machines", "External DNS");
    check(ctx.sd, external_dns, &probe::shared())
}

/// One lookup per name. Every name must resolve: none is a name the site may leave out, since
/// the Scout loader fetches from `carbide-static-pxe.forge` unless the site hands out a PXE
/// service URL. A name the site may point at servers of its own (the static-asset name, the
/// NTP names) warns on another address; the others must answer the VIP alone.
fn queries(sd: &SiteDef, unbound: IpAddr) -> Vec<Query> {
    let v = &sd.network.service_vips;
    NAMES
        .iter()
        .map(|(name, vip)| Query {
            label: name.to_string(),
            subject: name.to_string(),
            reverse: false,
            expect: match vip {
                Vip::Api => Expect::Exactly(BTreeSet::from([v.api])),
                Vip::Pxe => Expect::Exactly(BTreeSet::from([v.pxe])),
                Vip::StaticPxe => Expect::Site(BTreeSet::from([v.pxe])),
                Vip::Ntp => Expect::Site(v.ntp.iter().copied().collect()),
                Vip::Unbound => Expect::Exactly(BTreeSet::from([unbound])),
            },
            admin_only: false,
            lenient: false,
        })
        .collect()
}

/// The reply to each query, in order, from what the script printed: the `A` answer under `@@i`
/// and the `AAAA` answer under `@@i6`. `None` when the output holds no marker at all.
fn replies(text: &str, queries: usize) -> Option<Vec<Reply>> {
    let mut sections: Vec<(&str, String)> = Vec::new();
    for line in text.lines() {
        if let Some(n) = line.strip_prefix("@@") {
            sections.push((n.trim(), String::new()));
        } else if let Some((_, body)) = sections.last_mut() {
            body.push_str(line);
            body.push('\n');
        }
    }
    if sections.is_empty() {
        return None;
    }
    let section = |label: String| {
        sections
            .iter()
            .find(|(n, _)| *n == label)
            .map(|(_, b)| parse_dig(b))
    };
    Some(
        (0..queries)
            .map(|i| {
                let a =
                    section(i.to_string()).unwrap_or_else(|| Reply::Other("no output".to_string()));
                merge(a, section(format!("{i}{V6}")))
            })
            .collect(),
    )
}

fn check(sd: &SiteDef, external_dns: bool, runner: &Runner) -> eyre::Result<Outcome> {
    if external_dns {
        return Ok(Outcome::Skip(
            "the resolver is External DNS: `fabric.dns.resolution` asks it for the `.forge` names"
                .to_string(),
        ));
    }
    let Some(resolver) = sd.network.service_vips.unbound else {
        return Ok(Outcome::Skip(
            "no `network.serviceVips.unbound` stated, so no built-in unbound to ask; \
             `config.helm-prereqs.rules` compares that with the resolver decision"
                .to_string(),
        ));
    };
    let (vantages, deferred) = vantages(sd);
    let Some(v) = vantages.first() else {
        return Ok(Outcome::Skip(format!(
            "no vantage point stated: {}",
            deferred.join(", ")
        )));
    };
    let all = queries(sd, resolver);
    let refs: Vec<&Query> = all.iter().collect();
    let out = lookup_runner(runner, &refs)
        .run(&v.target, &["sh", "-c", &script(resolver, &refs)], None)
        .map_err(|e| eyre!("could not look up from {}: {e}", v.name))?;
    let Some(replies) = replies(&out.stdout_text(), refs.len()) else {
        return Err(eyre!(
            "could not look up from {}: the lookups gave no answer ({})",
            v.name,
            out.stderr_text().lines().next().unwrap_or("no output")
        ));
    };
    if replies.contains(&Reply::Missing) {
        return Err(eyre!(
            "could not look up from {}: `dig` is not installed there",
            v.name
        ));
    }
    // A resolver that answers nothing is one finding, not one per name.
    if replies.iter().all(|r| *r == Reply::NoServer) {
        return Ok(Outcome::Fail {
            observed: format!(
                "the built-in unbound at {resolver} did not answer {}",
                v.name
            ),
            fix: format!(
                "check that unbound runs, that its Service holds the VIP {resolver} \
                 (`network.serviceVips.unbound`) and that the site controller reaches it"
            ),
        });
    }
    let mut fails = Vec::new();
    let mut warns = Vec::new();
    for (q, reply) in refs.iter().zip(&replies) {
        match judge(q, reply) {
            Verdict::Ok(_) => {}
            Verdict::Warn(why) => warns.push(format!("{}: {why}", q.label)),
            Verdict::Fail(why) => fails.push(format!("{}: {why}", q.label)),
        }
    }
    if !fails.is_empty() {
        return Ok(Outcome::Fail {
            observed: fails.join("; "),
            fix: "give each name its address in the built-in unbound (the `localData` list of \
                  the `unbound` block in the Core values file), then run `setup.sh` again"
                .to_string(),
        });
    }
    if !warns.is_empty() {
        return Ok(Outcome::Warn {
            observed: warns.join("; "),
            fix: "if the site serves that name from servers of its own, ignore the warning; \
                  otherwise correct its entry in the `localData` list of the `unbound` block \
                  in the Core values file"
                .to_string(),
        });
    }
    Ok(Outcome::Pass(format!(
        "{} names resolve through {resolver} to their VIPs, asked from {}",
        refs.len(),
        v.name
    )))
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;
    use crate::fixture::Example;

    /// The names are the ones `config` looks for in the values of the built-in unbound, all of
    /// them and no other.
    #[test]
    fn the_names_are_the_ones_config_checks_the_unbound_for() {
        let config = include_str!("../../config.rs");
        let list = config
            .split_once("let expected_local:")
            .and_then(|(_, rest)| rest.split_once("];"))
            .map(|(list, _)| list)
            .expect("config.rs holds the list of `.forge` names");
        let in_config: Vec<&str> = list
            .split("(\"")
            .skip(1)
            .filter_map(|entry| entry.split_once('"'))
            .map(|(name, _)| name)
            .collect();
        let here: Vec<&str> = NAMES.iter().map(|(name, _)| *name).collect();
        assert_eq!(here, in_config);
    }

    /// A stand-in `ssh` that prints, for each name in order, the `dig` answer the case gives
    /// it: addresses, or a status with no record, or no server.
    fn unbound(dir: &Path, answers: &[(&str, &[&str])]) -> Runner {
        let path = dir.join("ssh");
        let mut script = String::new();
        for (i, (status, addrs)) in answers.iter().enumerate() {
            let name = NAMES[i].0;
            script.push_str(&format!("echo '@@{i}'\n"));
            if *status == "no server" {
                script.push_str("echo ';; no servers could be reached'\n");
            } else {
                script.push_str(&format!(
                    "echo ';; ->>HEADER<<- opcode: QUERY, status: {status}, id: 1'\n"
                ));
                for a in *addrs {
                    script.push_str(&format!("echo '{name}. 60 IN A {a}'\n"));
                }
            }
            // The built-in unbound holds no `AAAA` record for an IPv4 VIP.
            script.push_str(&format!(
                "echo '@@{i}{V6}'; echo ';; ->>HEADER<<- opcode: QUERY, status: NOERROR, id: 1'\n"
            ));
        }
        script.push_str("printf '\\n@nico-pre-exit=0@\\n' >&2");
        probe::write_script(&path, &script);
        Runner::default().with_ssh_program(path)
    }

    const API: &[&str] = &["10.10.126.208"];
    const PXE: &[&str] = &["10.10.126.197"];
    const NTP: &[&str] = &["10.10.126.199", "10.10.126.200", "10.10.126.201"];
    const UNBOUND: &[&str] = &["10.10.126.202"];

    /// What the example's unbound answers when every record is as planned, in the order of
    /// `NAMES`.
    fn planned() -> Vec<(&'static str, &'static [&'static str])> {
        [API, API, PXE, PXE, PXE, NTP, NTP, UNBOUND]
            .into_iter()
            .map(|addrs| ("NOERROR", addrs))
            .collect()
    }

    /// The whole check over the example: the first site controller asks the unbound VIP for
    /// each name. A wrong VIP and a missing record fail, each named; a name the site may serve
    /// itself warns on another address; a resolver that answers nothing is one finding.
    #[test]
    fn the_site_controller_asks_the_unbound_for_each_name() {
        let example = Example::new();
        example.with_ctx(|ctx| {
            let dir = tempfile::tempdir().unwrap();
            let outcome = |answers: &[(&str, &[&str])]| {
                check(ctx.sd, false, &unbound(dir.path(), answers)).unwrap()
            };

            assert_eq!(
                outcome(&planned()),
                Outcome::Pass(
                    "8 names resolve through 10.10.126.202 to their VIPs, asked from site \
                     controller sc1"
                        .to_string()
                )
            );

            // The PXE name at another address, and the static-asset name absent: both fail,
            // and the absent one is not the warning `fabric.dns.resolution` makes of it.
            let mut answers = planned();
            answers[2] = ("NOERROR", &["10.10.126.199"]);
            answers[4] = ("NXDOMAIN", &[]);
            let got = outcome(&answers);
            let Outcome::Fail { observed, .. } = &got else {
                panic!("{got:?}")
            };
            assert_eq!(
                observed,
                "carbide-pxe.forge: answers 10.10.126.199, expected 10.10.126.197; \
                 carbide-static-pxe.forge: NXDOMAIN"
            );

            // The static-asset name and an NTP name at the site's own servers: two warnings.
            let mut answers = planned();
            answers[4] = ("NOERROR", &["192.0.2.7"]);
            answers[5] = ("NOERROR", &["192.0.2.5"]);
            let got = outcome(&answers);
            let Outcome::Warn { observed, .. } = &got else {
                panic!("{got:?}")
            };
            assert!(
                observed.starts_with(
                    "carbide-static-pxe.forge: answers 192.0.2.7, the planned VIPs are \
                     10.10.126.197"
                ),
                "{observed}"
            );
            assert!(
                observed.contains("; carbide-ntp.forge: answers 192.0.2.5, the planned VIPs are"),
                "{observed}"
            );
            // The unbound's own name at another address fails, and the failure is what is
            // reported, without the warnings.
            answers[7] = ("NOERROR", &["10.10.0.11"]);
            let got = outcome(&answers);
            let Outcome::Fail { observed, .. } = &got else {
                panic!("{got:?}")
            };
            assert_eq!(
                observed,
                "unbound.forge: answers 10.10.0.11, expected 10.10.126.202"
            );

            let silent: Vec<(&str, &[&str])> = vec![("no server", &[]); NAMES.len()];
            let got = outcome(&silent);
            let Outcome::Fail { observed, .. } = &got else {
                panic!("{got:?}")
            };
            assert_eq!(
                observed,
                "the built-in unbound at 10.10.126.202 did not answer site controller sc1"
            );

            // Through the process-wide runner and the example's decisions, as the checklist
            // runs it.
            let got = probe::with_test_runner(unbound(dir.path(), &planned()), || run(ctx));
            assert!(matches!(got, Ok(Outcome::Pass(_))), "{got:?}");
        });
    }

    /// Where the check cannot reach a verdict it is an error, not a failure: a site controller
    /// without `dig`, and one whose command printed nothing.
    #[test]
    fn a_site_controller_that_cannot_ask_is_an_error() {
        let example = Example::new();
        example.with_ctx(|ctx| {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("ssh");
            let cases = [
                (
                    "echo '@@0'; echo 'sh: 1: dig: not found'",
                    "could not look up from site controller sc1: `dig` is not installed there",
                ),
                (
                    "echo 'Permission denied' >&2",
                    "could not look up from site controller sc1: the lookups gave no answer \
                     (Permission denied)",
                ),
            ];
            for (body, want) in cases {
                probe::write_script(
                    &path,
                    &format!("{body}\nprintf '\\n@nico-pre-exit=0@\\n' >&2"),
                );
                let runner = Runner::default().with_ssh_program(path.clone());
                let err = check(ctx.sd, false, &runner).unwrap_err();
                assert_eq!(err.to_string(), want);
            }
        });
    }

    /// The check has nothing to ask with External DNS, and without a planned unbound VIP: both
    /// are skipped, and nothing is run.
    #[test]
    fn the_check_is_skipped_without_a_built_in_unbound() {
        let none = Runner::default().with_ssh_program("/nonexistent/ssh");
        let example = Example::new();
        example.with_ctx(|ctx| {
            let got = check(ctx.sd, true, &none).unwrap();
            let Outcome::Skip(why) = &got else {
                panic!("{got:?}")
            };
            assert!(why.contains("`fabric.dns.resolution` asks it"), "{why}");
        });
        example.splice(
            "site-def.yaml",
            "    unbound: 10.10.126.202         # omit only with the resolver decision External DNS\n",
            "",
        );
        example.with_ctx(|ctx| {
            let got = check(ctx.sd, false, &none).unwrap();
            let Outcome::Skip(why) = &got else {
                panic!("{got:?}")
            };
            assert!(
                why.contains("no `network.serviceVips.unbound` stated"),
                "{why}"
            );
        });
    }
}
