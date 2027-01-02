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

//! `fabric.dns.api-name`: the API name resolves to the API VIP on every host the command-line
//! tools run on.
//!
//! The command-line tools reach the Core API by `site.apiHostname`, and they run on the host
//! `nico-pre` runs on and on the site controllers. A tool asks the host it runs on, so each of
//! those hosts is asked the way a tool asks: `getent ahosts`, which goes through the host's own
//! lookup (`/etc/hosts`, then whatever resolver the host is set to use). That resolver need not
//! be `network.nameServer`, which `fabric.dns.resolution` asks directly from one site
//! controller: the record can be in the site's resolver and still be out of reach of a host
//! that asks another one.
//!
//! The name need not resolve outside the site. Where the answer comes from is not looked at: an
//! entry in a host's `/etc/hosts` makes the tools work there, so it passes.

use std::collections::BTreeSet;
use std::net::IpAddr;
use std::time::Duration;

use eyre::eyre;

use super::own_host;
use crate::harness::{Ctx, Outcome};
use crate::probe::{self, Runner, Target};
use crate::sitedef::SiteDef;

/// How long one lookup is given, where the host has `timeout`: a resolver that does not answer
/// is then a finding about the name, not a command that never returned.
const LOOKUP_SECONDS: u64 = 20;
/// What the connection and the shell's start can take on top of the lookup.
const SETUP_SECONDS: u64 = 30;

/// What a host without `getent` prints instead of a lookup.
const NO_GETENT: &str = "nogetent";

/// The lookup of the name given as the script's first argument: the status `getent` ended
/// with, then what it printed. The name is an argument, never part of the script's text. No
/// `--` stands before it: the `getent` of musl takes that for a key and finds nothing.
fn script() -> String {
    format!(
        r#"if ! command -v getent >/dev/null 2>&1; then echo {NO_GETENT}; exit 0; fi
t=; command -v timeout >/dev/null 2>&1 && t='timeout {LOOKUP_SECONDS}'
out=$($t getent ahosts "$1" 2>&1); echo "status=$?"; printf '%s\n' "$out""#
    )
}

pub(super) fn run(ctx: &Ctx) -> eyre::Result<Outcome> {
    check(ctx.sd, &probe::shared(), &Target::Local)
}

/// What one host answered.
#[derive(Debug, Clone, PartialEq)]
enum Answer {
    /// The addresses the name has there.
    Addresses(BTreeSet<IpAddr>),
    /// Nothing there knows the name.
    NotFound,
    /// The lookup was ended after [`LOOKUP_SECONDS`].
    TimedOut,
    /// The host could not be asked: why.
    Unread(String),
}

fn parse(text: &str) -> Answer {
    let mut lines = text.lines().filter(|l| !l.trim().is_empty());
    let Some(first) = lines.next() else {
        return Answer::Unread("the lookup printed nothing".to_string());
    };
    if first.trim() == NO_GETENT {
        return Answer::Unread("`getent` is not installed there".to_string());
    }
    let Some(status) = first
        .trim()
        .strip_prefix("status=")
        .and_then(|s| s.parse::<i32>().ok())
    else {
        return Answer::Unread(format!("the lookup printed `{}`", first.trim()));
    };
    let printed: Vec<&str> = lines.collect();
    match status {
        0 => {
            let mut addresses = BTreeSet::new();
            for line in &printed {
                // `10.10.126.208   STREAM api.site1.dc1.example.net`; a link-local address
                // carries its interface after `%`.
                let word = line.split_whitespace().next().unwrap_or_default();
                let bare = word.split('%').next().unwrap_or_default();
                match bare.parse::<IpAddr>() {
                    Ok(address) => {
                        addresses.insert(address);
                    }
                    Err(_) => {
                        return Answer::Unread(format!(
                            "`getent ahosts` printed `{}`",
                            line.trim()
                        ));
                    }
                }
            }
            if addresses.is_empty() {
                Answer::Unread("`getent ahosts` succeeded and printed no address".to_string())
            } else {
                Answer::Addresses(addresses)
            }
        }
        // `getent` ends with 2 when the key is not found in the database.
        2 => Answer::NotFound,
        // `timeout` ends with 124 when it ended the command.
        124 => Answer::TimedOut,
        other => Answer::Unread(format!(
            "`getent ahosts` ended with status {other}: {}",
            printed.first().map_or("no output", |l| l.trim())
        )),
    }
}

#[derive(Debug, PartialEq)]
enum Verdict {
    Ok,
    Fail(String),
    Unread(String),
}

fn judge(name: &str, vip: IpAddr, answer: &Answer) -> Verdict {
    match answer {
        Answer::Addresses(got) if got.len() == 1 && got.contains(&vip) => Verdict::Ok,
        Answer::Addresses(got) => Verdict::Fail(format!(
            "`{name}` resolves to {}, expected {vip}",
            got.iter()
                .map(IpAddr::to_string)
                .collect::<Vec<_>>()
                .join(", ")
        )),
        Answer::NotFound => Verdict::Fail(format!("`{name}` does not resolve")),
        Answer::TimedOut => Verdict::Fail(format!(
            "the lookup of `{name}` did not finish in {LOOKUP_SECONDS} seconds"
        )),
        Answer::Unread(why) => Verdict::Unread(why.clone()),
    }
}

/// The hosts the command-line tools run on: the host `nico-pre` runs on (`own`), then each site
/// controller over SSH to its `hostName`.
fn hosts(sd: &SiteDef, own: &Target) -> Vec<(String, Target)> {
    let mut out = vec![(own_host::NAME.to_string(), own.clone())];
    out.extend(sd.hosts.site_controllers.iter().map(|sc| {
        (
            format!("site controller {}", sc.host_name),
            Target::Ssh(sc.host_name.clone()),
        )
    }));
    out
}

fn check(sd: &SiteDef, runner: &Runner, own: &Target) -> eyre::Result<Outcome> {
    let name = sd.site.api_hostname.as_str();
    let vip = sd.network.service_vips.api;
    // `getent` would take such a name for an option.
    if name.starts_with('-') {
        return Err(eyre!("site.apiHostname `{name}` starts with a hyphen"));
    }
    let runner = runner.clone().with_timeout(
        runner
            .timeout()
            .max(Duration::from_secs(LOOKUP_SECONDS + SETUP_SECONDS)),
    );
    let script = script();
    let (mut held, mut fails, mut unread) = (Vec::new(), Vec::new(), Vec::new());
    for (label, target) in hosts(sd, own) {
        let answer = match runner.run(&target, &["sh", "-c", &script, "sh", name], None) {
            Ok(out) => parse(&out.stdout_text()),
            Err(e) => Answer::Unread(e.to_string()),
        };
        match judge(name, vip, &answer) {
            Verdict::Ok => held.push(label),
            Verdict::Fail(why) => fails.push(format!("{label}: {why}")),
            Verdict::Unread(why) => unread.push(format!("{label}: {why}")),
        }
    }
    if !fails.is_empty() {
        // The hosts that could not be asked are named beside the failures, not dropped, and
        // so are the hosts that resolve the name: a host that differs from the others (an
        // entry in its `/etc/hosts`) is then stated, not left to be worked out.
        let mut observed = fails;
        observed.extend(unread.iter().map(|u| format!("could not look up on {u}")));
        if !held.is_empty() {
            observed.push(format!("resolves to {vip} on: {}", held.join(", ")));
        }
        return Ok(Outcome::Fail {
            observed: observed.join("; "),
            fix: format!(
                "make `{name}` resolve to the API VIP {vip} on each host named: a record in the \
                 DNS that host uses (`resolvectl status` or `/etc/resolv.conf` there names it; it \
                 need not be `network.nameServer`), or an entry in its `/etc/hosts`"
            ),
        });
    }
    if !unread.is_empty() {
        return Err(eyre!("could not look up on {}", unread.join("; ")));
    }
    Ok(Outcome::Pass(format!(
        "{} host{} `{name}` to {vip}: {}",
        held.len(),
        if held.len() == 1 {
            " resolves"
        } else {
            "s resolve"
        },
        held.join(", ")
    )))
}

#[cfg(test)]
mod tests {
    use super::super::frr;
    use super::*;
    use crate::fixture::Example;

    /// What the script printed in a Debian 12 container (glibc 2.36), the names in its
    /// `/etc/hosts`.
    const REAL: &str = include_str!("fixtures/getent-ahosts-linux.txt");

    fn real(heading: &str) -> String {
        frr::fixture_section(REAL, heading)
    }

    fn addresses(list: &[&str]) -> Answer {
        Answer::Addresses(list.iter().map(|a| a.parse().unwrap()).collect())
    }

    /// The script's output read as an answer: the real captures, and the forms that were not
    /// captured (an IPv6 address, a link-local one with its interface, a lookup that was ended,
    /// a host without `getent`, another status).
    #[test]
    fn the_lookup_output_is_read_as_an_answer() {
        let cases = [
            (real("one address"), addresses(&["10.10.126.208"])),
            (
                real("two addresses"),
                addresses(&["10.10.126.99", "10.10.126.208"]),
            ),
            (real("no such name"), Answer::NotFound),
            (
                "status=0\nfd00:10::208    STREAM api.site1.dc1.example.net\nfd00:10::208    DGRAM\n\
                 10.10.126.208   STREAM\n"
                    .to_string(),
                addresses(&["fd00:10::208", "10.10.126.208"]),
            ),
            (
                "status=0\nfe80::1%eth0    STREAM api.site1.dc1.example.net\n".to_string(),
                addresses(&["fe80::1"]),
            ),
            ("status=124\n".to_string(), Answer::TimedOut),
            (
                "nogetent\n".to_string(),
                Answer::Unread("`getent` is not installed there".to_string()),
            ),
            (
                "status=1\nUnknown database: ahosts\n".to_string(),
                Answer::Unread(
                    "`getent ahosts` ended with status 1: Unknown database: ahosts".to_string(),
                ),
            ),
            (
                "status=0\n".to_string(),
                Answer::Unread("`getent ahosts` succeeded and printed no address".to_string()),
            ),
            (
                String::new(),
                Answer::Unread("the lookup printed nothing".to_string()),
            ),
            (
                "Welcome to sc1\n".to_string(),
                Answer::Unread("the lookup printed `Welcome to sc1`".to_string()),
            ),
        ];
        for (text, want) in cases {
            assert_eq!(parse(&text), want, "{text:?}");
        }
    }

    /// Only the API VIP alone passes: another address, an address beside it, no answer and a
    /// lookup that did not finish fail, each saying what was seen; a host that could not be
    /// asked is neither.
    #[test]
    fn only_the_api_vip_alone_passes() {
        let name = "api.site1.dc1.example.net";
        let vip: IpAddr = "10.10.126.208".parse().unwrap();
        let cases = [
            (addresses(&["10.10.126.208"]), Verdict::Ok),
            (
                addresses(&["10.10.126.99"]),
                Verdict::Fail(
                    "`api.site1.dc1.example.net` resolves to 10.10.126.99, expected 10.10.126.208"
                        .to_string(),
                ),
            ),
            (
                addresses(&["10.10.126.99", "10.10.126.208"]),
                Verdict::Fail(
                    "`api.site1.dc1.example.net` resolves to 10.10.126.99, 10.10.126.208, \
                     expected 10.10.126.208"
                        .to_string(),
                ),
            ),
            (
                Answer::NotFound,
                Verdict::Fail("`api.site1.dc1.example.net` does not resolve".to_string()),
            ),
            (
                Answer::TimedOut,
                Verdict::Fail(
                    "the lookup of `api.site1.dc1.example.net` did not finish in 20 seconds"
                        .to_string(),
                ),
            ),
            (
                Answer::Unread("`getent` is not installed there".to_string()),
                Verdict::Unread("`getent` is not installed there".to_string()),
            ),
        ];
        for (answer, want) in cases {
            assert_eq!(judge(name, vip, &answer), want, "{answer:?}");
        }
    }

    /// A stand-in `ssh`: each host prints what `by_name` gives for its name, and any other
    /// prints `otherwise`.
    fn site(dir: &std::path::Path, by_name: &[(&str, &str)], otherwise: &str) -> Runner {
        let path = dir.join("ssh");
        let case = |pattern: &str, out: &str| {
            format!("{pattern}) cat <<'NICO_EOF'\n{out}\nNICO_EOF\n;;\n")
        };
        let cases: String = by_name
            .iter()
            .map(|(name, out)| case(&format!("*\\ {name}\\ *"), out))
            .collect();
        probe::write_script(
            &path,
            &format!(
                "case \"$*\" in\n{cases}{}esac\nprintf '\\n@nico-pre-exit=0@\\n' >&2",
                case("*", otherwise)
            ),
        );
        Runner::default().with_ssh_program(path)
    }

    /// The whole check over the example: the host `nico-pre` runs on and the three site
    /// controllers are each asked. All answering the API VIP pass, naming the hosts; a host
    /// that does not resolve the name and one that resolves it elsewhere fail, each named, and
    /// the hosts that resolve it are named after them; a host that cannot be asked is an error
    /// alone and is named beside a failure.
    #[test]
    fn every_host_the_tools_run_on_is_asked() {
        let example = Example::new();
        example.with_ctx(|ctx| {
            let dir = tempfile::tempdir().unwrap();
            let own = Target::Ssh("this-host".to_string());
            let vip = real("one address");
            let none = real("no such name");
            let other = vip.replace("10.10.126.208", "10.10.126.99");

            let outcome = check(ctx.sd, &site(dir.path(), &[], &vip), &own).unwrap();
            assert_eq!(
                outcome,
                Outcome::Pass(
                    "4 hosts resolve `api.site1.dc1.example.net` to 10.10.126.208: the host \
                     nico-pre runs on, site controller sc1, site controller sc2, site controller \
                     sc3"
                    .to_string()
                )
            );

            let mixed = [
                ("this-host", none.as_str()),
                ("sc2", other.as_str()),
                ("sc3", "nogetent"),
            ];
            let Outcome::Fail { observed, fix } =
                check(ctx.sd, &site(dir.path(), &mixed, &vip), &own).unwrap()
            else {
                panic!("not a failure")
            };
            assert_eq!(
                observed,
                "the host nico-pre runs on: `api.site1.dc1.example.net` does not resolve; site \
                 controller sc2: `api.site1.dc1.example.net` resolves to 10.10.126.99, expected \
                 10.10.126.208; could not look up on site controller sc3: `getent` is not \
                 installed there; resolves to 10.10.126.208 on: site controller sc1"
            );
            assert!(
                fix.starts_with(
                    "make `api.site1.dc1.example.net` resolve to the API VIP 10.10.126.208"
                ),
                "{fix}"
            );

            // With no host that resolves the name, none is named as resolving it.
            let Outcome::Fail { observed, .. } =
                check(ctx.sd, &site(dir.path(), &[], &none), &own).unwrap()
            else {
                panic!("not a failure")
            };
            assert!(
                observed
                    .ends_with("site controller sc3: `api.site1.dc1.example.net` does not resolve"),
                "{observed}"
            );

            let unread = [("sc3", "nogetent")];
            let err = check(ctx.sd, &site(dir.path(), &unread, &vip), &own)
                .unwrap_err()
                .to_string();
            assert_eq!(
                err,
                "could not look up on site controller sc3: `getent` is not installed there"
            );

            // A site controller `ssh` cannot reach is named with `ssh`'s reason.
            let failing = Runner::default().with_ssh_program("false");
            let err = check(ctx.sd, &failing, &own).unwrap_err().to_string();
            assert!(
                err.contains("could not look up on the host nico-pre runs on: ")
                    && err.contains("site controller sc3: "),
                "{err}"
            );
        });
    }

    /// The script, run as written. The name reaches `getent` as one argument, under `timeout`
    /// where the host has it, and the status `getent` ends with is printed before its
    /// output; a host without `getent` says so.
    #[test]
    fn the_script_looks_the_name_up_as_an_argument() {
        let script = script();
        assert!(script.contains("timeout 20"), "{script}");
        let run = |path: &std::path::Path, name: &str| {
            let out = std::process::Command::new("/bin/sh")
                .args(["-c", &script, "sh", name])
                .env("PATH", path)
                .output()
                .unwrap();
            String::from_utf8_lossy(&out.stdout).into_owned()
        };

        let empty = tempfile::tempdir().unwrap();
        assert_eq!(run(empty.path(), "api.site1.dc1.example.net"), "nogetent\n");

        // A `getent` that prints its arguments and ends as for a name nothing knows.
        let plain = tempfile::tempdir().unwrap();
        probe::write_script(
            &plain.path().join("getent"),
            "for a; do echo \"ARG: $a\"; done; exit 2",
        );
        assert_eq!(
            run(plain.path(), "api.site1.dc1.example.net; id"),
            "status=2\nARG: ahosts\nARG: api.site1.dc1.example.net; id\n"
        );

        // With `timeout` on the host, the lookup runs under it.
        let timed = tempfile::tempdir().unwrap();
        probe::write_script(&timed.path().join("getent"), "exit 0");
        probe::write_script(&timed.path().join("timeout"), "echo \"$*\"; exit 124");
        assert_eq!(
            run(timed.path(), "api.site1.dc1.example.net"),
            "status=124\n20 getent ahosts api.site1.dc1.example.net\n"
        );
        assert_eq!(parse("status=124\n20 getent ahosts\n"), Answer::TimedOut);
    }
}
