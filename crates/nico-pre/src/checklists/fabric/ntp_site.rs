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

//! `fabric.cp.ntp-site`: the server each site controller follows is one of the site's NTP
//! servers.
//!
//! A site controller whose time client was left as its image has it follows the image's public
//! servers. That works while the site reaches the internet, and nothing says whether it was
//! meant. This check cannot tell a choice from an oversight, so it only warns: it names the
//! server each controller follows when that server is not one of `network.ntpServers`.
//!
//! The servers of `network.ntpServers` that are NICo's own (`network.serviceVips.ntp`) are left
//! out of the comparison: they run on the site controllers, which cannot take their time from
//! them. Whether a controller follows a server at all is `fabric.cp.ntp-source`.

use std::net::IpAddr;

use eyre::eyre;

use super::{frr, ntp_source};
use crate::harness::{Ctx, Outcome};
use crate::probe::{self, Runner, Target};
use crate::sitedef::SiteDef;

const FIX: &str = "nothing, when the site controllers are meant to follow other servers. When \
                   nobody set them (a time client left as its image has it follows the image's \
                   public servers), put the site's servers in the client's configuration \
                   (`/etc/systemd/timesyncd.conf`, `/etc/chrony/chrony.conf`, \
                   `/etc/ntpsec/ntp.conf`)";

pub(super) fn run(ctx: &Ctx) -> eyre::Result<Outcome> {
    check(ctx.sd, &probe::shared())
}

fn check(sd: &SiteDef, runner: &Runner) -> eyre::Result<Outcome> {
    let stated = &sd.network.ntp_servers;
    if stated.is_empty() {
        return Ok(Outcome::Skip("no network.ntpServers stated".to_string()));
    }
    let own = &sd.network.service_vips.ntp;
    let site: Vec<IpAddr> = stated
        .iter()
        .filter(|a| !own.contains(a))
        .copied()
        .collect();
    if site.is_empty() {
        return Ok(Outcome::Skip(
            "every server of network.ntpServers is one of NICo's own (network.serviceVips.ntp), \
             which run on the site controllers and cannot give them their time"
                .to_string(),
        ));
    }
    let listed = site
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join(", ");

    // `held`: follows a listed server. `findings`: follows another. `left`: follows none, which
    // is the other check's finding. `unread`: the server could not be told.
    let (mut held, mut findings, mut left, mut unread) =
        (Vec::new(), Vec::new(), Vec::new(), Vec::new());
    for sc in &sd.hosts.site_controllers {
        let label = &sc.host_name;
        let sections = match frr::read(runner, &Target::Ssh(label.clone()), ntp_source::SCRIPT) {
            Ok(sections) => sections,
            Err(e) => {
                unread.push(format!("{label}: {e}"));
                continue;
            }
        };
        let state = ntp_source::read(&sections);
        let Some((service, server)) = state.following() else {
            left.push(label.clone());
            continue;
        };
        match server.parse::<IpAddr>() {
            Err(_) => unread.push(format!(
                "{label}: `{service}` follows `{server}`, which is not an address"
            )),
            Ok(address) if site.contains(&address) => held.push(format!("{label} ({server})")),
            Ok(_) => findings.push(format!(
                "{label}: `{service}` follows {server}, which is not one of \
                 `network.ntpServers` ({listed})"
            )),
        }
    }
    let not_compared = if left.is_empty() {
        None
    } else {
        Some(format!(
            "not compared, following no server (that is `fabric.cp.ntp-source`): {}",
            left.join(", ")
        ))
    };

    if !findings.is_empty() {
        let mut observed = findings;
        observed.extend(
            unread
                .iter()
                .map(|u| format!("could not tell the server of {u}")),
        );
        observed.extend(not_compared);
        return Ok(Outcome::Warn {
            observed: observed.join("; "),
            fix: FIX.to_string(),
        });
    }
    if !unread.is_empty() {
        return Err(eyre!("could not tell the server of {}", unread.join("; ")));
    }
    if held.is_empty() {
        return Ok(Outcome::Skip(
            "no site controller follows a server: see `fabric.cp.ntp-source`".to_string(),
        ));
    }
    let note = not_compared.map(|n| format!("; {n}")).unwrap_or_default();
    Ok(Outcome::Pass(format!(
        "{} site controller{} a server of network.ntpServers: {}{note}",
        held.len(),
        if held.len() == 1 {
            " follows"
        } else {
            "s follow"
        },
        held.join(", ")
    )))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fixture::Example;

    /// What a site controller prints for the script when its systemd-timesyncd follows
    /// `server`.
    fn follows(server: &str) -> String {
        format!(
            "@@nico-pre:units@@\nsystemd-timesyncd.service\n@@nico-pre:ntpq@@\n\
             @@nico-pre:chrony@@\n@@nico-pre:timesyncd@@\n       Server: {server} (ntp.example)\n      \
             Stratum: 2\n@@nico-pre:servers@@\n@@nico-pre:dhcp@@\nno\n"
        )
    }

    /// What one prints when no time client runs.
    fn no_client() -> String {
        "@@nico-pre:units@@\n@@nico-pre:ntpq@@\n@@nico-pre:chrony@@\n@@nico-pre:timesyncd@@\n\
         @@nico-pre:servers@@\n@@nico-pre:dhcp@@\nno\n"
            .to_string()
    }

    /// A stand-in `ssh`: each site controller prints what `by_name` gives for its `hostName`,
    /// and any other prints `otherwise`.
    fn site(dir: &std::path::Path, by_name: &[(&str, String)], otherwise: &str) -> Runner {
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

    /// Site controllers that follow a listed server pass; one that follows another is a
    /// warning that names its server and the listed ones; one that follows none is left to the
    /// other check; one that cannot be read is an error alone and is named beside a warning.
    #[test]
    fn the_server_followed_is_compared_with_the_listed_ones() {
        let example = Example::new();
        example.with_ctx(|ctx| {
            let dir = tempfile::tempdir().unwrap();
            let listed = follows("10.10.0.21");
            let public = follows("185.125.190.56");

            let second = [("sc2", follows("10.10.0.22"))];
            let Outcome::Pass(text) = check(ctx.sd, &site(dir.path(), &second, &listed)).unwrap()
            else {
                panic!("not a pass")
            };
            assert_eq!(
                text,
                "3 site controllers follow a server of network.ntpServers: sc1 (10.10.0.21), \
                 sc2 (10.10.0.22), sc3 (10.10.0.21)"
            );

            let mixed = [("sc2", public.clone()), ("sc3", no_client())];
            let Outcome::Warn { observed, fix } =
                check(ctx.sd, &site(dir.path(), &mixed, &listed)).unwrap()
            else {
                panic!("not a warning")
            };
            assert_eq!(
                observed,
                "sc2: `systemd-timesyncd` follows 185.125.190.56, which is not one of \
                 `network.ntpServers` (10.10.0.21, 10.10.0.22); not compared, following no \
                 server (that is `fabric.cp.ntp-source`): sc3"
            );
            assert!(fix.starts_with("nothing, when the site controllers"), "{fix}");

            let one_left = [("sc3", no_client())];
            let Outcome::Pass(text) = check(ctx.sd, &site(dir.path(), &one_left, &listed)).unwrap()
            else {
                panic!("not a pass")
            };
            assert_eq!(
                text,
                "2 site controllers follow a server of network.ntpServers: sc1 (10.10.0.21), \
                 sc2 (10.10.0.21); not compared, following no server (that is \
                 `fabric.cp.ntp-source`): sc3"
            );

            let outcome = check(ctx.sd, &site(dir.path(), &[], &no_client())).unwrap();
            assert!(
                matches!(&outcome, Outcome::Skip(why) if why.starts_with("no site controller follows")),
                "{outcome:?}"
            );

            let silent = [("sc1", String::new())];
            let err = check(ctx.sd, &site(dir.path(), &silent, &listed))
                .unwrap_err()
                .to_string();
            assert!(
                err.starts_with("could not tell the server of sc1: no output"),
                "{err}"
            );
            let Outcome::Warn { observed, .. } =
                check(ctx.sd, &site(dir.path(), &silent, &public)).unwrap()
            else {
                panic!("not a warning")
            };
            assert!(
                observed.contains("; could not tell the server of sc1: no output"),
                "{observed}"
            );
        });
    }

    /// NICo's own NTP servers are not compared: with only those listed the check does not
    /// apply, and beside a site server they are left out of the list a warning names.
    #[test]
    fn the_servers_nico_runs_are_left_out() {
        let dir = tempfile::tempdir().unwrap();
        let public = follows("185.125.190.56");

        let only_own = Example::new();
        only_own.splice(
            "site-def.yaml",
            "ntpServers: [10.10.0.21, 10.10.0.22]",
            "ntpServers: [10.10.126.199, 10.10.126.200]",
        );
        only_own.with_ctx(|ctx| {
            let outcome = check(ctx.sd, &site(dir.path(), &[], &public)).unwrap();
            assert!(
                matches!(&outcome, Outcome::Skip(why) if why.contains("NICo's own")),
                "{outcome:?}"
            );
        });

        let beside = Example::new();
        beside.splice(
            "site-def.yaml",
            "ntpServers: [10.10.0.21, 10.10.0.22]",
            "ntpServers: [10.10.126.199, 10.10.0.21]",
        );
        beside.with_ctx(|ctx| {
            let Outcome::Warn { observed, .. } = check(
                ctx.sd,
                &site(
                    dir.path(),
                    &[("sc1", public.clone())],
                    &follows("10.10.0.21"),
                ),
            )
            .unwrap() else {
                panic!("not a warning")
            };
            assert_eq!(
                observed,
                "sc1: `systemd-timesyncd` follows 185.125.190.56, which is not one of \
                 `network.ntpServers` (10.10.0.21)"
            );
        });
    }
}
