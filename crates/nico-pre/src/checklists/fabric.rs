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

//! `nico-pre-fabric`: the fabric from a site controller and its DPU, against the datacenter worksheet.

mod api_name;
mod bfb_registry;
mod bgp_sessions;
pub(in crate::checklists) mod bmc_gateway;
mod bmc_routes;
mod clock;
mod cluster_vip;
mod cp_oob;
mod cp_oob_isolation;
mod curl;
mod default_route;
pub(in crate::checklists) mod dhcp_api_path;
mod dhcp_api_placement;
mod dns;
mod dpu_reach;
mod evpn_peering;
pub(in crate::checklists) mod frr;
mod hostname;
mod kube;
mod leaf_password;
mod link_mtu;
mod lldp;
mod mtu;
mod ntp;
mod ntp_site;
mod ntp_source;
mod oob_address;
mod own_host;
mod registry_tls;
mod return_path;
mod route_targets;
mod underlay_mtu;
mod vantage;

use std::sync::OnceLock;

use crate::check::{Row, Status};
use crate::harness::{self, Check, Ctx};

/// Which checks can run at a stage of the bring-up, as `--scope` selects them. The others are
/// reported as deferred, naming the scope.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub(crate) enum Scope {
    /// What needs the DPF operator installed (`setup.sh` phase 5b) and Core not yet deployed
    /// (phase 6): the registry the DPUs pull from and the DPU-cluster endpoint answer from a site
    /// controller. Before phase 5b nothing owns the VIP and there is no `bfb-registry`, so a probe
    /// cannot pass; a run without this scope defers these checks. The question whether a DPU
    /// reaches them is an `ingest` check.
    DpfInstalled,
    /// What needs Core deployed (`setup.sh` phase 6): a relayed DHCP request sent from a site
    /// controller reaches the NICo DHCP server and its hook reaches the NICo API, and the DHCP and
    /// API pods run on different nodes. Before Core there is no DHCP server to answer; a run
    /// without this scope defers the checks.
    CoreInstalled,
    /// Every check of the table, the staged ones included, whatever the stage of the bring-up:
    /// a check that cannot pass yet fails or errors in its own row.
    All,
}

/// The scopes whose checks a run without a scope leaves out, since they can pass only at a later
/// stage of the bring-up.
const STAGED: [Scope; 2] = [Scope::DpfInstalled, Scope::CoreInstalled];

impl Scope {
    fn name(self) -> &'static str {
        match self {
            Scope::DpfInstalled => "dpf-installed",
            Scope::CoreInstalled => "core-installed",
            Scope::All => "all",
        }
    }

    /// Where in the bring-up the checks of a staged scope become possible, for the text that
    /// defers them.
    fn stage(self) -> &'static str {
        match self {
            Scope::DpfInstalled => "after setup.sh phase 5b, before Core",
            Scope::CoreInstalled => "after setup.sh phase 6, with Core deployed",
            Scope::All => "",
        }
    }

    /// The staged scope that holds the check `id`, if any.
    fn staged_for(id: &str) -> Option<Scope> {
        STAGED.into_iter().find(|s| s.checks().contains(&id))
    }

    /// The checks of the scope. `All` names none here: it takes every check, see [`Scope::includes`].
    fn checks(self) -> &'static [&'static str] {
        match self {
            Scope::DpfInstalled => &["fabric.dpf.bfb-registry", "fabric.dpf.cluster-vip"],
            Scope::CoreInstalled => &[
                "fabric.dhcp.api-path",
                "fabric.dhcp.api-placement",
                "fabric.dns.forge-names",
            ],
            Scope::All => &[],
        }
    }

    /// Whether a run with this scope runs the check `id`. The hostname check runs in every scope:
    /// a machine that cannot resolve its own hostname makes every read of the run wait, and the
    /// scoped runs read machines too.
    fn includes(self, id: &str) -> bool {
        self == Scope::All || id == HOSTNAME_CHECK || self.checks().contains(&id)
    }
}

/// The check that explains the timeouts of the reads after it: it runs whatever the scope.
const HOSTNAME_CHECK: &str = "fabric.dpu.hostname";

/// Whether a run with `scope` leaves the check `id` out: with a scope, a check it does not
/// include; without one, a check of a staged scope.
fn is_outside(scope: Option<Scope>, id: &str) -> bool {
    match scope {
        Some(scope) => !scope.includes(id),
        None => Scope::staged_for(id).is_some(),
    }
}

static SCOPE: OnceLock<Option<Scope>> = OnceLock::new();

/// Sets the scope of this run, from the command line. Set once, before the checklist runs.
pub(crate) fn configure_scope(scope: Option<Scope>) {
    SCOPE.set(scope).ok();
}

/// Sets the time server of `--time-reference` for `fabric.clock.skew`, from the command line.
/// Set once, before the checklist runs.
pub(crate) fn configure_time_reference(server: Option<String>) {
    clock::configure(server);
}

/// The scope of this run.
fn scope() -> Option<Scope> {
    #[cfg(test)]
    if let Some(scope) = TEST_SCOPE.with(|slot| slot.get()) {
        return scope;
    }
    SCOPE.get().copied().flatten()
}

#[cfg(test)]
thread_local! {
    static TEST_SCOPE: std::cell::Cell<Option<Option<Scope>>> = const { std::cell::Cell::new(None) };
}

/// Runs `f` with `scope` as this run's scope on this thread.
#[cfg(test)]
fn with_test_scope<T>(scope: Option<Scope>, f: impl FnOnce() -> T) -> T {
    /// Clears the override when `f` returns or panics, so a failed test leaves nothing behind.
    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            TEST_SCOPE.with(|slot| slot.set(None));
        }
    }
    TEST_SCOPE.with(|slot| slot.set(Some(scope)));
    let _reset = Reset;
    f()
}

/// Why the check `id` is not run: it lies outside the scope of this run, or it needs the staged
/// scope that is not given (the checks of [`STAGED`] are left out of a run without a scope).
fn deferral(scope: Option<Scope>, id: &str) -> String {
    match (scope, Scope::staged_for(id)) {
        (Some(scope), _) => format!("outside --scope {}", scope.name()),
        (None, Some(staged)) => format!("needs --scope {} ({})", staged.name(), staged.stage()),
        (None, None) => String::new(),
    }
}

/// Runs the fabric table. With a scope the checks outside it are reported as deferred, and one
/// named in `--only` that the scope leaves out is an error that says so. Without a scope the
/// whole table runs but for the checks of the [`STAGED`] scopes, which are deferred the same
/// way, since they can pass only at a later stage of the bring-up. With `--scope all` the whole
/// table runs.
pub(super) fn run(ctx: &Ctx, only: &[String], skip: &[String]) -> Vec<Row> {
    let scope = scope();
    let outside = |id: &str| is_outside(scope, id);
    let known = |id: &str| CHECKS.iter().any(|c| c.id == id);
    let mut rows: Vec<Row> = only
        .iter()
        .filter(|id| known(id) && outside(id))
        .map(|id| {
            let (expected, fix) = match (scope, Scope::staged_for(id)) {
                (Some(_), staged) => (
                    "a check inside the --scope of this run",
                    // The scope that runs it, when it has one: a rerun without --scope would
                    // defer it again.
                    staged.map_or(
                        "run it without --scope, or name a check of the scope (`nico-pre checks` lists the ids)".to_string(),
                        |s| format!("run it with `--scope {}` {}, or `--scope all`", s.name(), s.stage()),
                    ),
                ),
                (None, staged) => (
                    "a check of a run without --scope",
                    staged.map_or(String::new(), |s| {
                        format!("run it with `--scope {}` {}", s.name(), s.stage())
                    }),
                ),
            };
            Row::error(id.clone(), expected, deferral(scope, id)).with_fix(fix)
        })
        .collect();
    let inside: Vec<Check> = CHECKS
        .iter()
        .filter(|c| !outside(c.id))
        .map(|c| Check {
            id: c.id,
            expected: c.expected,
            detail: c.detail,
            run: c.run,
        })
        .collect();
    // `--only` ids that name a check outside the scope are answered above; what is left selects
    // among the checks inside. Nothing left of a non-empty list selects nothing.
    // Argument errors (an unknown id, an id in both lists) are found against the whole table, so
    // they are said whatever the scope leaves out; the lists the harness gets hold only ids it
    // runs, so none is said twice.
    rows.extend(harness::argument_rows(CHECKS, only, skip));
    let only_inside: Vec<String> = only
        .iter()
        .filter(|id| known(id) && !outside(id) && !skip.contains(id))
        .cloned()
        .collect();
    let skip_inside: Vec<String> = skip
        .iter()
        .filter(|id| known(id) && !outside(id) && !only.contains(id))
        .cloned()
        .collect();
    if only.is_empty() || !only_inside.is_empty() {
        rows.extend(harness::run(&inside, ctx, &only_inside, &skip_inside));
    }
    if only.is_empty() {
        rows.extend(
            CHECKS
                .iter()
                .filter(|c| outside(c.id) && !skip.iter().any(|s| s == c.id))
                .map(|c| {
                    Row::new(
                        c.id,
                        Status::Skip,
                        c.expected,
                        format!("deferred: {}", deferral(scope, c.id)),
                    )
                }),
        );
    }
    rows
}

pub(crate) const CHECKS: &[Check] = &[
    Check {
        id: "fabric.dpu.hostname",
        expected: "each site controller and control-plane DPU resolves its own hostname",
        detail: "Reads: over SSH, on each site controller (to its `hostName`) and on each \
                 control-plane DPU over `dpuSsh` (with `no DPU` the controllers only): the \
                 machine's `hostname`, whether `getent ahosts` finds it, and whether `sudo -n \
                 true` prints `unable to resolve host` (`sudo` then waits for the failed lookup \
                 before every command, so the checks that read the machine through `sudo` are \
                 slow or run out of time). The check comes first in the table so its reason \
                 stands before the timeouts it explains, and it runs in every `--scope`. A read \
                 that times out in another check does not name this check as the likely cause \
                 (the decision of #10491): its reason is already in the report, first.\n\
                 Pass: every machine resolves its hostname and `sudo` prints no warning; \
                 observed `sc1 (host1), the DPU of sc1 (dpu1)`.\n\
                 Fail: a machine whose hostname does not resolve, or whose `sudo` warns; the \
                 machine and its hostname are named; fix: add the hostname to `/etc/hosts` \
                 there (for example `127.0.1.1 <hostname>`), or make the resolver answer for \
                 it.\n\
                 Skip: none. A DPU without `dpuSsh` is listed as deferred in the result. A \
                 machine that cannot be read, that prints no hostname, that has no `getent`, or \
                 whose `sudo -n true` fails for any reason but the warning (it wants a \
                 password), is an error, not a pass.\n\
                 Test: the parse of the three sections, each way a hostname fails, and the \
                 whole check over a stand-in `ssh`.",
        run: Some(hostname::run),
    },
    Check {
        id: "fabric.dpu.reach",
        expected: "each control-plane DPU answers on the addresses stated for it: its OS over SSH and its BMC",
        detail: "Reads: `hosts.siteControllers[]` of the site definition: `dpuSsh`, `dpuBmc` and \
                 `bmc`. The DPU's OS is asked with the `ssh` the other checks use, running \
                 `true`. The DPU's BMC and the host BMC are asked from the host `nico-pre` runs \
                 on, by one `python3` program that connects to TCP port 443 of each (3 seconds \
                 each): no login is made and no password is used. The host BMC is asked only to \
                 tell two failures apart; whether it answers is `stage.reach.bmcs`.\n\
                 Pass: every DPU answers on each address stated for it; observed `3 \
                 control-plane DPUs answer on the addresses stated: sc1 (SSH 10.10.248.55, BMC \
                 10.10.248.52), ...`.\n\
                 Warn: a DPU whose BMC does not answer while its OS does: no `fabric` check \
                 needs the BMC.\n\
                 Fail: a DPU whose OS does not answer on SSH, with what `ssh` said. What else \
                 answers says where to look. Its BMC silent too and the host BMC answering: the \
                 DPU's management port, which its OS and its BMC share (the cable, the switch \
                 port, its VLAN), or addresses that changed. The host BMC silent too: the \
                 controller's OOB prefix or its gateway. Its BMC answering: the DPU's OS. A DPU \
                 that answers and does not accept the login fails too, naming the login. The \
                 checks that read a DPU still end in an error of their own when it is silent; \
                 this check says why once.\n\
                 Skip: with `no DPU`; when no site controller states `dpuSsh` or `dpuBmc`. A \
                 controller that states neither is listed as deferred in the result. No \
                 `python3` on this host, or a program that prints nothing for an address, is an \
                 error, not a pass.\n\
                 Test: what `ssh` prints for each way it ends; the real program against a port \
                 on localhost that is listened on and one that is not (skipped where `python3` \
                 is not installed); the whole check over a stand-in `ssh`, one case per \
                 finding.",
        run: Some(dpu_reach::run),
    },
    Check {
        id: "fabric.cp-oob.addresses",
        expected: "what answers in the control-plane OOB prefixes is what the site definition states there: each host BMC, DPU BMC and DPU OS at its address, and the gateway",
        detail: "Reads: `network.segments.controlPlaneOob[]` (each prefix and its gateway) and \
                 `hosts.siteControllers[]` (`bmc`, `dpuBmc`, `dpuSsh`) of the site definition. \
                 One `python3` program on the host `nico-pre` runs on looks at every address of \
                 each prefix (IPv4, no larger than a /24) and at each stated address outside \
                 them: it connects to TCP port 22 and port 443, and where 443 answers it reads \
                 the Redfish service root, `/redfish/v1`, which needs no login. A host BMC is a \
                 root whose `Vendor` is not Nvidia; a DPU's BMC one whose `Vendor` is Nvidia and \
                 whose `Product` names BlueField, or that has no `Product` and says BlueField \
                 anywhere. An address where SSH answers with no Redfish is a DPU's OS or the \
                 gateway. The gateway is not taken from the site definition: the check logs in \
                 to each DPU's OS at its stated `dpuSsh` (the login of the other checks), has it \
                 say that it is a BlueField, and asks for its route back to this host with `ip \
                 route get`, through the interface the session arrived on and in that \
                 interface's VRF (a DPU keeps its OOB interface in a management VRF); the next \
                 hop is the gateway of its prefix. An SSH-only address that is not the gateway \
                 and was not logged in to is reported as SSH with no Redfish, not as a DPU's \
                 OS. The kind of a device is established, not which server it belongs to.\n\
                 Pass: every stated address answers as the device stated there, the stated \
                 gateway is the one a DPU names, and nothing else answers in the prefixes; \
                 observed `14 addresses looked at in 1 control-plane OOB prefix, 10 answer, \
                 each as stated: sc1 (bmc 10.10.248.49, dpuBmc 10.10.248.52, dpuSsh \
                 10.10.248.55), ...; gateway 10.10.248.62 as a DPU names it`. A prefix that \
                 states no DPU has no DPU to ask: its gateway is said to be not verified.\n\
                 Warn: a device that answers in a prefix and is stated for no site controller \
                 (with what its SSH server says of itself); a stated address that lies in no \
                 `controlPlaneOob` prefix; a prefix that is not swept; and, in a prefix where no \
                 DPU could be logged in to, or where the DPU's route names no gateway inside the \
                 prefix (the route is shown), each SSH-only address, which is then a DPU's OS \
                 or the gateway and is not guessed.\n\
                 Fail: a stated address where nothing answers, or where another kind of device \
                 answers; a stated `bmc` or `dpuBmc` where SSH answers and Redfish does not is \
                 said in those words (`where Redfish does not answer and SSH does`). When the same kind of device answers in that prefix at an address \
                 stated for nothing, that address is named: the device may have been given a \
                 new address, as happens after a reboot. A stated gateway that is not the one a \
                 DPU names fails, naming both. Fix: correct the site definition, or give the \
                 device its address back.\n\
                 Skip: none. A service root with no `Vendor` cannot be told and is an error \
                 that names the address; so is no `python3` on this host.\n\
                 Test: the rule that tells an address, case by case; the next hop read from \
                 each form of `ip route get`; the real program against ports on localhost \
                 (skipped where `python3` is not installed; the read of a real service root is \
                 not run); the whole check over a stand-in `ssh`, one case per finding.",
        run: Some(cp_oob::run),
    },
    Check {
        id: "fabric.dpu.oob-address",
        expected: "the OOB interface of each control-plane DPU's OS holds one address, its own, with the mask of its control-plane OOB prefix",
        detail: "Reads: on each control-plane DPU over `dpuSsh`: the address the SSH session \
                 arrived at, the interface that holds it (whatever its name), and every \
                 address of that interface that is not link-local (`ip -o addr show`). Only \
                 the addresses of the family the session arrived on are counted. A DPU's OS \
                 and its BMC share one management port: an address added by hand to the OS's \
                 interface stays until the DPU reboots, and when another device owns it two \
                 machines answer for it. `fabric.cp-oob.addresses` looks from outside and sees \
                 only the machine that wins at that moment; this check asks the DPU.\n\
                 Pass: every DPU's interface holds its own address alone, with the mask of the \
                 `controlPlaneOob` prefix it lies in; observed `3 control-plane DPUs hold one \
                 address on their OOB interface: the DPU of sc1 (10.10.248.55/28 on oob_net0), \
                 ...`.\n\
                 Warn: the mask of the DPU's own address is not that of its `controlPlaneOob` \
                 prefix. An address that lies in no listed prefix has no mask to compare with.\n\
                 Fail: the interface holds a second address, whoever it belongs to; observed \
                 `the DPU of sc1: `oob_net0` holds its own 10.10.248.55/28 and also \
                 10.10.248.52/24 (stated as `dpuBmc` of sc1)`. What the site definition states \
                 at the other address is added when it states it. Fix: remove the other \
                 address from the interface and from whatever configures it.\n\
                 Skip: with `no DPU`; when no site controller states `dpuSsh`. A DPU without it \
                 is listed as deferred in the others' result. With no finding, a DPU that \
                 cannot be read is an error, not a pass; beside a finding it is named.\n\
                 Test: the whole check over a stand-in `ssh`: one address, a second address \
                 that is another device's, a second address nobody states, a wrong mask, an \
                 address of the other family beside them, a DPU that prints nothing and one \
                 whose session names no interface.",
        run: Some(oob_address::run),
    },
    Check {
        id: "fabric.cp-oob.isolation",
        expected: "no site controller reaches the site controllers' own out-of-band devices: their host BMCs, their DPUs' BMCs and their DPUs' OOB ports",
        detail: "Reads: every `bmc`, `dpuBmc` and `dpuSsh` address of `hosts.siteControllers`; \
                 on each site controller, over SSH to its `hostName`, a `python3` program \
                 that tries one TCP connection to each of them (port 443 for a BMC, port 22 \
                 for a DPU's OS), all at once, three seconds each. The datacenter owns the \
                 site controllers' own out-of-band segment: NICo is not to manage its own \
                 controllers, no NICo component reaches those devices, and the control-plane \
                 DPU never imports that segment's route target \
                 (`scripts/control-plane-dpu/control-plane-network.md`). The site definition \
                 does not state that route target, so the check does not read a file: it \
                 tries the path.\n\
                 Pass: no site controller reaches any of them; observed `3 site controllers \
                 reach none of the 9 out-of-band addresses stated for the site controllers \
                 (`bmc`, `dpuBmc`, `dpuSsh`)`.\n\
                 Fail: a device is reached, whether its port answers or refuses the \
                 connection; observed `` `bmc` of sc2 (10.10.248.50) is reached from sc1, sc3 \
                 (port 443 answers)``, one finding per device, with the site controllers that \
                 reach it. Fix: the datacenter is not to export that segment with a route \
                 target the site controllers' DPUs import.\n\
                 Skip: with `no DPU`. With no finding, a site controller that cannot be read, \
                 or that has no `python3`, is an error, not a pass; beside a finding it is \
                 named.\n\
                 Test: the devices from the site definition; the real program against ports \
                 on localhost, one open and one closed (skipped where `python3` is not \
                 installed); the whole check over a stand-in `ssh`: silence, a device that \
                 answers, one that refuses, a site controller without `python3`.",
        run: Some(cp_oob_isolation::run),
    },
    Check {
        id: "fabric.clock.skew",
        expected: "the clock of each site controller and control-plane DPU is within 5 seconds of the reference: the clock of the host `nico-pre` runs on, or the time server of --time-reference",
        detail: "Reads: over SSH, on each site controller (to its `hostName`) and on each \
                 control-plane DPU over `dpuSsh` (with `no DPU` the controllers only): `date -u \
                 +%s`. The clock of the host `nico-pre` runs on is read just before and just \
                 after the call, and only the part of a difference that lies outside that \
                 window is counted, so a login that takes long cannot make a clock look wrong. \
                 The reference is this host's clock. With `--time-reference <server>` it is \
                 that time server: this host asks it once (one SNTP exchange on UDP port 123, \
                 by a `python3` program), and every clock, this host's included, is compared \
                 with the server's time. The result always names the reference. Whether a \
                 machine has a time source is not looked at.\n\
                 Pass: every machine within 5 seconds; observed `reference: this host's clock; \
                 6 machines within 5 s of it: sc1, sc2, sc3, the DPU of sc1, ...`.\n\
                 Fail: a machine 5 seconds or more off; observed `reference: this host's \
                 clock; the DPU of sc2: its clock reads 2025-12-02 11:20:40 UTC, 392 days 10 h \
                 behind the reference (2026-12-29 21:45:01 UTC)`. With this host's clock as \
                 the reference, when every machine is off by about the same amount the result \
                 says that this host's clock may be the one that is wrong. A machine that \
                 could not be read is named beside those that are off. Fix: set the clock and \
                 give the machine a time source; with a wrong clock a certificate looks not yet \
                 valid, or expired.\n\
                 Skip: none. A DPU without `dpuSsh` is listed as deferred in the result. With \
                 no clock off, a machine that cannot be read, or that prints no time, is an \
                 error, not a pass. A time server of `--time-reference` that does not answer, \
                 or that says it is not synchronised, is an error: no other reference is used \
                 in its place.\n\
                 Test: the difference counted outside the window of the call; the real time \
                 server program against a server on localhost (skipped where `python3` is not \
                 installed); the whole check over a stand-in `ssh` whose machines print this \
                 host's time moved by a set amount, with each reference.",
        run: Some(clock::run),
    },
    Check {
        id: "fabric.dpu.ntp-source",
        expected: "each control-plane DPU has a time client that is synchronised to a server",
        detail: "Reads: on each control-plane DPU over `dpuSsh`: the active services whose \
                 names say time (`systemctl list-units`, matched by pattern, so `ntpsec@mgmt`, \
                 ntpsec in the management VRF of a BlueField image, is found), and what the \
                 client says it follows: `ntpq -pn` for ntpsec or ntpd, `chronyc -n sources` \
                 for chrony, `timedatectl timesync-status` for systemd-timesyncd. The servers \
                 the client is configured with are read from its files (`/etc/ntpsec/ntp.conf` \
                 and the servers ntpsec was given by DHCP, `/etc/chrony/chrony.conf` and the \
                 files of `/etc/chrony/conf.d` and `/etc/chrony/sources.d`, \
                 `/etc/systemd/timesyncd.conf`). A DPU has no clock that keeps time while it is \
                 off, so its time is what this client gets; whether its clock is right now is \
                 `fabric.clock.skew`.\n\
                 Pass: every DPU's client follows a server; observed `3 control-plane DPUs \
                 synchronised: the DPU of sc1 (ntpsec@mgmt to 10.1.1.10, stratum 1), ...`.\n\
                 Warn: a DPU where a time service runs that is not one of the three (named): \
                 whether it is synchronised is not known.\n\
                 Fail: a DPU whose client runs and follows no server, with the servers it is \
                 configured with and, for ntpsec, whether DHCP gave it any; a DPU where no time \
                 client runs. Fix: give the DPU time servers it can reach from its OOB network, \
                 in the DHCP answer there or in the client's configuration.\n\
                 Skip: with `no DPU`; when no site controller states `dpuSsh`. A DPU without it \
                 is listed as deferred in the others' result. With no finding, a DPU that \
                 cannot be read is an error, not a pass; beside a finding it is named.\n\
                 Test: what each client prints, read case by case (`ntpq` as ntpsec printed it \
                 on a BlueField DPU whose servers were out of reach); the whole check over a \
                 stand-in `ssh`, one case per finding.",
        run: Some(ntp_source::run),
    },
    Check {
        id: "fabric.cp.ntp-source",
        expected: "each site controller has a time client that is synchronised to a server",
        detail: "Reads: on each site controller, over SSH to its `hostName`: what \
                 `fabric.dpu.ntp-source` reads on a DPU. The active services whose names say \
                 time (`systemctl list-units`, matched by pattern), and what the client says it \
                 follows: `chronyc -n sources` for chrony, `timedatectl timesync-status` for \
                 systemd-timesyncd, `ntpq -pn` for ntpsec or ntpd. The servers the client is \
                 configured with are read from its files (`/etc/chrony/chrony.conf` and the \
                 files of `/etc/chrony/conf.d` and `/etc/chrony/sources.d`, \
                 `/etc/systemd/timesyncd.conf`, `/etc/ntpsec/ntp.conf`). Whether the clock is \
                 right now is `fabric.clock.skew`: a site controller keeps time while it is \
                 off, so one with no time source can agree with the others today and drift \
                 away later.\n\
                 Pass: every site controller's client follows a server; observed `3 site \
                 controllers synchronised: sc1 (chrony to 10.1.1.10, stratum 2), ...`.\n\
                 Warn: a site controller where a time service runs that is not one of the \
                 three (named): whether it is synchronised is not known.\n\
                 Fail: a site controller whose client runs and follows no server, with the \
                 servers it is configured with; a site controller where no time client runs. \
                 Fix: give the site controller time servers it can reach, in its time client's \
                 configuration.\n\
                 Skip: none. With no finding, a site controller that cannot be read is an \
                 error, not a pass; beside a finding it is named.\n\
                 Test: the whole check over a stand-in `ssh`: a pass that names each client \
                 and server, a client that reaches no server, a site controller that prints \
                 nothing. What each client prints is read case by case under \
                 `fabric.dpu.ntp-source`.",
        run: Some(ntp_source::run_cp),
    },
    Check {
        id: "fabric.cp.ntp-site",
        expected: "the server each site controller follows is one of `network.ntpServers`",
        detail: "Reads: `network.ntpServers` and `network.serviceVips.ntp`; on each site \
                 controller, over SSH to its `hostName`, the server its time client follows, \
                 read as `fabric.cp.ntp-source` reads it. The servers of `network.ntpServers` \
                 that are also in `network.serviceVips.ntp` are NICo's own: they run on the \
                 site controllers, which cannot take their time from them, so they are left \
                 out of the comparison. A time client left as its image has it follows the \
                 image's public servers, which works while the site reaches the internet. \
                 This check cannot tell that from a choice, so it never fails.\n\
                 Pass: every site controller that follows a server follows a listed one; \
                 observed `3 site controllers follow a server of network.ntpServers: sc1 \
                 (10.10.0.21), ...`.\n\
                 Warn: a site controller follows a server that is not listed; observed `sc2: \
                 `systemd-timesyncd` follows 185.125.190.56, which is not one of \
                 `network.ntpServers` (10.10.0.21, 10.10.0.22)`. Fix: nothing when that is \
                 meant; when nobody set the site controller's time servers, put the site's in \
                 its time client's configuration.\n\
                 Skip: when `network.ntpServers` is empty; when every server in it is one of \
                 NICo's own; when no site controller follows a server. A site controller that \
                 follows none is `fabric.cp.ntp-source`'s finding: it is named as not compared \
                 and does not change this result. With no warning, a site controller that \
                 cannot be read, or whose client names a server that is not an address, is an \
                 error, not a pass; beside a warning it is named.\n\
                 Test: the whole check over a stand-in `ssh`: listed servers, a server that is \
                 not listed, a site controller that follows none, one that prints nothing; the \
                 site definition with only NICo's own servers listed, and with one beside a \
                 site server.",
        run: Some(ntp_site::run),
    },
    Check {
        id: "fabric.bgp.sessions",
        expected: "BGP sessions to the ToRs established, with the DPU's ASN of the site definition",
        detail: "Reads: on each control-plane DPU over `dpuSsh`, inside the `doca-hbn` container \
                 found with `crictl`: FRR `vtysh -c 'show bgp summary json'` (the DPU's user needs \
                 `sudo` for `crictl`); the peers of the uplinks (`p0_if`, `p1_if`, or the ports \
                 `siteControllers[].uplinks` lists, which FRR names by the interface); the DPU's \
                 ASN (`bgpAsnStart` plus its `nodeId`, or `asnLayout`). The site definition \
                 states no ASN for the ToRs: the DPU peers `remote-as external`, so a ToR may \
                 have any ASN but the DPU's own, and each ToR may have its own (`datacenterAsn` \
                 is the ASN of the datacenter's route targets, not of its ToRs).\n\
                 Pass: every uplink's peer has an IPv4 session, and an IPv6 one where it is \
                 configured, Established with the DPU's stated ASN; observed names each \
                 uplink's ToR ASN: `sc1: p0_if, p1_if Established (IPv4), local 4244766861, \
                 remote 65034 (p0_if), 65034 (p1_if)`.\n\
                 Fail: an uplink with no IPv4 session, a session in any state but Established \
                 (named), an Established one where the DPU has another ASN than the stated one \
                 (both named), or one whose ToR reports the DPU's own ASN or none; fix: the \
                 ToR's BGP configuration toward the DPU's ports, or the ASN layout in the site \
                 definition.\n\
                 Skip: with `no DPU`, where the controllers run no FRR and MetalLB peers with the \
                 ToRs (see `platform.metallb.ready`); when no controller states `dpuSsh`. A \
                 controller without it is listed as deferred in the others' result. A DPU that \
                 cannot be read (no running `doca-hbn` container, unreadable output, a refused \
                 `sudo`; the error carries the first line of stderr) is an error, not a pass.\n\
                 Test: FRR's JSON as FRR 9.1 printed it for unnumbered peers (captured in two \
                 containers: Established, a differing password, the peer gone); the judge over \
                 each failure; the whole check over a stand-in `ssh` for the example's three \
                 controllers.",
        run: Some(bgp_sessions::run),
    },
    Check {
        id: "fabric.cp.mtu",
        expected: "the interface that carries each site controller's default route has the MTU of `network.siteControllerMtuSize`",
        detail: "Reads: `network.siteControllerMtuSize`; on each site controller, over SSH to \
                 its `hostName`, its default route (`ip route show default`, IPv4, else IPv6), \
                 the interface that route names and the MTU of that interface. \
                 `siteControllerMtuSize` is the MTU of the site controller's own interface \
                 toward its DPU: the control-plane DPU scripts write it into the host's netplan \
                 (`/etc/netplan/99_config.yaml`) and nowhere else. No packet is sent: what the \
                 path carries is `fabric.mtu.path`.\n\
                 Pass: every site controller's interface has the stated MTU; observed `3 site \
                 controllers have the stated MTU of 1500 on the interface that carries the \
                 default route: sc1 (ens1np0), ...`.\n\
                 Fail: the interface has another MTU; observed names the site controller, the \
                 interface, its MTU and the stated one. Fix: the interface's MTU in the host's \
                 netplan, or `network.siteControllerMtuSize`.\n\
                 Skip: none. With no finding, a site controller that cannot be read, that has \
                 no default route, or whose interface gives no MTU is an error, not a pass; \
                 beside a finding it is named.\n\
                 Test: the whole check over a stand-in `ssh`: the stated MTU, another MTU, no \
                 default route, a site controller that prints nothing.",
        run: Some(link_mtu::run_cp),
    },
    Check {
        id: "fabric.dpu.mtu",
        expected: "the uplinks and the host-facing port of each control-plane DPU have an MTU of 9216, in its OS and in HBN",
        detail: "Reads: on each control-plane DPU over `dpuSsh`: the MTU of `p0`, `p1` and \
                 `pf0hpf` in the DPU's OS, and of `p0_if`, `p1_if` and `pf0hpf_if` inside the \
                 HBN container (`sudo crictl exec`). HBN sets these ports to 9216 at startup, \
                 and the setting can be lost there when the ports are renamed. On a managed \
                 DPU the NICo agent sets it again; a control-plane DPU has no agent, and the \
                 control-plane DPU scripts set no MTU on the DPU. The value is not taken from \
                 the site definition: `siteControllerMtuSize` is the host's. No packet is \
                 sent.\n\
                 Pass: every port is at 9216; observed `3 control-plane DPUs: the uplinks and \
                 the host-facing port at 9216 in the OS and in HBN: the DPU of sc1, ...`.\n\
                 Fail: a port at another MTU; observed `the DPU of sc1: an MTU that is not 9216 \
                 on p0 (1500), p0_if in HBN (1500)`. Fix: set the port's MTU to 9216 on the \
                 DPU, as the NICo agent does on a managed DPU.\n\
                 Skip: with `no DPU`; when no site controller states `dpuSsh`. A DPU without it \
                 is listed as deferred in the others' result. With no finding, a DPU that \
                 cannot be read, where no HBN container runs, or that gives no MTU for a port \
                 is an error, not a pass; beside a finding it is named.\n\
                 Test: the whole check over a stand-in `ssh`: every port at 9216, a port at \
                 another MTU in the OS and in HBN, a port with no MTU.",
        run: Some(link_mtu::run_dpu),
    },
    Check {
        id: "fabric.underlay.mtu",
        expected: "from each control-plane DPU, every tunnel the control plane uses carries a packet of `siteControllerMtuSize` plus 50 bytes, and of the largest segment MTU plus 50 bytes",
        detail: "Reads: `network.siteControllerMtuSize`, the site controllers' addresses, \
                 the gateway and `mtu` of the admin segment and of each `managedHostBmc` and \
                 `hostInband` segment, and `network.pathMtu`; on each site controller over SSH \
                 to its `hostName`, the address its session names for the host `nico-pre` runs \
                 on; on each control-plane DPU over `dpuSsh`, inside the \
                 HBN container: for each destination of the control plane (every other site \
                 controller, the gateway of the admin segment and of each `managedHostBmc` and \
                 `hostInband` segment, the host `nico-pre` runs on, and the default route) the \
                 route in \
                 the control-plane VRF (`vtysh -c 'show ip route vrf vpc_<controlPlaneVni> \
                 <address> json'`) and its tunnel endpoints, the IPv4 next hops FRR marks \
                 `onLink` (through a `vxlan` interface for an imported route, the VRF's `_l3` \
                 interface for one of its own VNI); then, from the DPU's own tunnel address (the `local` of its VXLAN \
                 interface), `ping -M do -c 1 -W 1` to each distinct endpoint: a small packet, \
                 one of `siteControllerMtuSize` plus 50 bytes, and one of the largest segment \
                 MTU (at most `pathMtu`) plus 50 bytes when that is larger. The DPU sends everything \
                 that leaves its site controller in VXLAN, which adds 50 bytes, so the fabric \
                 must carry that much more than the site controller's MTU between the two \
                 tunnel addresses. A site controller cannot send above its own MTU, which is \
                 why `fabric.mtu.path` cannot test this; the DPU's uplinks carry 9216. The \
                 site controllers' own `controlPlaneOob` segments are not a destination, and \
                 their `mtu` is not counted: the control plane is not to reach them \
                 (`fabric.cp-oob.isolation`). \
                 The larger size is not a packet of the control plane: managed hosts are told \
                 the MTU of their segment and their traffic shares switches with these \
                 tunnels, so it samples the fabric for them. A switch often drops an echo that \
                 follows another closely: each size is tried three times, a second apart, and \
                 the small packet twice. IPv4 only.\n\
                 Pass: every tunnel endpoint that answers a small packet answers both sizes; \
                 observed, one sentence per DPU, `the DPU of sc1 (from 10.10.105.1): 1550 and \
                 9050 bytes carried to 3 tunnel endpoints: 10.10.105.2 (for site controller sc2), \
                 10.10.103.10, 10.10.103.11 (for admin, the default route)`, endpoints that \
                 serve the same destinations named together, followed by what was not \
                 measured: an endpoint that does not answer `ping`, a destination with no \
                 route or whose route names no tunnel endpoint, and the host `nico-pre` runs on \
                 when the site controller does not name its address.\n\
                 Warn: an endpoint answers `siteControllerMtuSize` plus 50 bytes and not the \
                 largest segment MTU plus 50 in three tries, or the DPU cannot send that size \
                 itself; a DPU none of whose tunnel endpoints answers a small packet, or none of \
                 whose destinations has a tunnel endpoint, so that nothing was measured from \
                 it.\n\
                 Fail: an endpoint answers a small packet and not one of \
                 `siteControllerMtuSize` plus 50 bytes in three tries; \
                 observed names the DPU, its tunnel address, the size, the endpoint and what \
                 it serves. A DPU that cannot send that size itself (its uplink carries less) \
                 fails with `fabric.dpu.mtu` named. Fix: the MTU of the switch ports between \
                 the DPU and those tunnel endpoints.\n\
                 Skip: with `no DPU`; when the `smn` decision is not SMN on the control-plane \
                 DPU, since the DPU then routes the site controller's traffic in its default \
                 VRF without a tunnel; when no site controller states `dpuSsh`. A DPU without \
                 it is listed as deferred in the others' result. With no finding, a DPU that \
                 cannot be read, or whose HBN names no tunnel address, is an error, not a \
                 pass; beside a finding it is named.\n\
                 Test: the tunnel endpoints read from a route as FRR prints it, in both forms \
                 of interface; the \
                 destinations and the command from the site definition; the whole check over \
                 a stand-in `ssh`: tunnels that carry the sizes, a drop at each size, a DPU \
                 that cannot send, an endpoint that does not answer, a destination with no \
                 route, a site controller whose session names no address, one size when the \
                 two are equal.",
        run: Some(underlay_mtu::run),
    },
    Check {
        id: "fabric.mtu.path",
        expected: "from a site controller, a do-not-fragment packet the size of its MTU reaches the gateway of every segment the control plane reaches, and the host `nico-pre` runs on",
        detail: "Reads: the gateway and `mtu` of the segments the control plane reaches (admin, \
                 each `managedHostBmc`, each `hostInband`), `network.siteControllerMtuSize` and \
                 `network.pathMtu`; `ping -M do -s \
                 <payload> -c 1` (tried up to three times before a silence counts as a drop) over \
                 SSH on the first site controller. The size is the segment's `mtu`, at most \
                 `pathMtu` and at most `siteControllerMtuSize`: a segment configured below the \
                 path MTU (the BMC and OOB segments are commonly 1500 on a 9000 fabric) is judged \
                 against its own, and a site controller cannot send above its own MTU, so \
                 nothing larger is asked of the path from it (what the fabric carries above \
                 that is `fabric.underlay.mtu`). The site controllers' own `controlPlaneOob` \
                 segments are left out: the control plane is not to reach them \
                 (`fabric.cp-oob.isolation`), so a gateway there that stays silent is as it \
                 should be. The host `nico-pre` runs on is probed too, since it answers before \
                 any managed-host segment does: at the address the site controller's SSH \
                 session names for it, with a packet of the MTU of that host's interface which \
                 holds the address (`ip -o addr show to <address>` run on that host), at most \
                 `pathMtu` and `siteControllerMtuSize`. A site controller is in \
                 none of these segments, so a result is the controller's path to the gateway, not \
                 what a host in the segment can send: that is `ingest.admin-data.mtu` and its \
                 siblings (planned for v2.7).\n\
                 Pass: the packet is answered on every segment and by the host; observed `4 \
                 segments: each carries its MTU (1500, 9000); the host nico-pre runs on \
                 (10.10.0.5): a packet of 1500 bytes reaches it`, with `no more than the site \
                 controllers' own MTU of 1500 sent` when a segment's MTU is above it. The host \
                 is listed as deferred, with the reason, when the site controller's session \
                 names no address for it or no interface of the host holds that address (the \
                 session was translated on the way): what it can receive is then not known.\n\
                 Warn: a gateway, or the host, that does not answer even a 128-byte probe, which \
                 says nothing about the MTU (ICMP may be filtered there); fix: allow echo from \
                 the site controller.\n\
                 Fail: the packet is dropped and a smaller one passes; observed names the segment \
                 or the host, \
                 the site controller and the largest size that passed, found from the MTU `ping` \
                 reports (probed before it is reported as passing, since a later hop can carry \
                 less) or by halving; fix: the switch or interface MTU on the path.\n\
                 Skip: never. A site controller without `ping`, or whose `ping` cannot send the \
                 probe at all (no `-M`, no route), is an error, not a pass.\n\
                 Test: the search over a modelled path (passes at once; a drop is searched down or \
                 taken from the reported MTU; a silent gateway is not measured; a lost packet at \
                 the full size or in a step is not a drop; a `ping` that cannot run is an error); \
                 `ping` output captured from a Linux host; the whole check over a stand-in `ssh` \
                 whose link carries 9000 and then 1500 bytes; the host probed at what its \
                 interface carries, a drop on the way to it, and a host whose address no \
                 interface holds.",
        run: Some(mtu::run),
    },
    Check {
        id: "fabric.evpn.route-targets",
        expected: "the route targets of the table are imported and exported as stated",
        detail: "Reads: with the SMN on the control-plane DPU, on each DPU over `dpuSsh`, inside \
                 the `doca-hbn` container: FRR `show running-config` for the BGP instance of the \
                 control-plane VRF (`vpc_<network.fnn.controlPlaneVni>`) and `show bgp l2vpn evpn \
                 route json`; `network.fnn.routeTargets` (managedNodeBmc, adminNetwork, \
                 siteController), `datacenterAsn` for the imports, and `siteControllerRoutesAsn` of \
                 the control-plane DPU site yaml (else `datacenterAsn`) for the export, as the \
                 DPU's startup configuration renders them. Route targets the site yaml adds \
                 (`routeTargetsToImport`) are not judged.\n\
                 Pass: the VRF imports the three route targets and exports the site controller one, \
                 and EVPN routes learned from a peer carry the managedNodeBmc and adminNetwork \
                 targets (the DPU originates the site controller target itself, so a route with it \
                 proves nothing, and a route the DPU originates is not counted as received); \
                 observed `sc1: vpc_60020 imports 65034:900, 65034:50400, 65034:50100, exports \
                 65034:50100; routes received for 65034:900, 65034:50400`.\n\
                 Fail: a route target missing from the imports or the export, or no EVPN route \
                 carrying one of the two the DPU does not originate; observed names the route \
                 target, what it is for and the direction; a VRF FRR has no BGP instance for is \
                 named; fix: the `fnn` block of the site yaml, or the route targets the ToR \
                 advertises.\n\
                 Skip: when the `smn` decision (stated, or read from the site yaml: an `fnn` block) \
                 is not `SMN on the control-plane DPU`, with `no DPU`, without `network.fnn`, or \
                 when no controller states `dpuSsh` (a controller without it is deferred in the \
                 others' result). A DPU that cannot be read is an error, not a pass.\n\
                 Test: FRR's running configuration as FRR 9.1 printed it for a VRF's route targets \
                 (captured in a container); EVPN routes written by hand (the containers have no VRF \
                 device, so no type 5 route could be captured), the empty table as FRR prints it, \
                 and a route target only a locally originated path carries; the judge over each \
                 difference; the whole check over a stand-in `ssh` for the example's three \
                 controllers.",
        run: Some(route_targets::run),
    },
    Check {
        id: "fabric.uplinks.lldp",
        expected: "both uplinks up with LLDP neighbours on the expected ToRs",
        detail: "Reads: in the OS of each control-plane DPU over `dpuSsh` (the site controller \
                 itself over SSH to its `hostName` with `no DPU`): `sudo lldpcli show neighbors \
                 -f json0` (`json0`, because `-f json` prints `interface` as an object for one \
                 neighbour and a list for several) and `ip -j link show dev <port>` for each \
                 uplink; `siteControllers[].uplinks` (port, tor, torPort) for the ports and the \
                 expected neighbours, and `p0` and `p1` for a DPU whose list is absent. The \
                 ToR is compared with the neighbour's LLDP system name (case and a domain \
                 suffix ignored), `torPort` with its port id or port description. A \
                 control-plane DPU as its install scripts build it runs no LLDP daemon: where \
                 `lldpcli` gives no answer (not installed, or no daemon), the ToR's own \
                 announcement is read off the wire, one received LLDP frame per uplink: `sudo \
                 timeout 70 tcpdump -i <port> -Q in -c 1 -xx ether proto 0x88cc`, all uplinks \
                 at once (`-Q in` leaves out the frames the machine's own port sends; the frame \
                 is printed as hex and decoded here: system name, port id, port description). A \
                 switch announces itself every 30 seconds unless it is set otherwise, so on \
                 such a machine the check takes up to 70 seconds.\n\
                 Pass: each uplink's link is up with an LLDP neighbour that is the ToR and port \
                 named; observed `sc1: p0 -> dc1-tor-01 Ethernet1/1, p1 -> dc1-tor-02 \
                 Ethernet1/1`.\n\
                 Warn: one uplink listed (no path survives its loss), or `uplinks` absent, so \
                 the neighbours were counted and not compared with the cabling plan.\n\
                 Fail: an uplink whose link is down, that has no neighbour (with a capture: no \
                 frame came within the wait), or whose neighbour is another ToR or port (both \
                 named); fix: the cabling, LLDP on the ToR port, or the list.\n\
                 Skip: only when no uplink could be read; a controller whose uplinks cannot be \
                 known (no `dpuSsh`; with `no DPU` no `uplinks` list) is listed as deferred in \
                 the others' result. A machine that cannot be read (neither `lldpcli` nor \
                 `tcpdump` answers, a refused `sudo`, no such interface; the error carries the \
                 first line of the output, of both when they differ) is an error, not a pass.\n\
                 Test: `lldpcli` and `ip` output as lldpd 1.0.16 and iproute2 printed it with \
                 two daemons across a veth pair (captured in a container); a frame of that \
                 lldpd as tcpdump 4.99.3 printed it, with the output of a capture that got no \
                 frame and of one on a missing interface (captured the same way); the judge \
                 over each difference from the plan; the whole check over a stand-in `ssh`, \
                 with and without an LLDP daemon.",
        run: Some(lldp::run),
    },
    Check {
        id: "fabric.bmc-segments.gateway",
        expected: "each site controller reaches the gateway of every managed-host BMC segment",
        detail: "Reads: each `network.segments.managedHostBmc` gateway (where the segment's \
                 DHCP relay runs and where NICo's replies to the BMCs go first); on each site \
                 controller over SSH to its `hostName`, one script with `ping -c 3 -W 2` per \
                 gateway (one reply is enough). The controller sends the echo over its own path, \
                 the DPU, the ToR and the overlay, so nothing is placed in the segment and \
                 nothing changes in the network.\n\
                 Pass: every controller gets an answer from every gateway; observed `3 site \
                 controllers reach the gateway of every managed-host BMC segment (2 gateways)`.\n\
                 Warn: a gateway that does not answer and says nothing, which says nothing about \
                 the path (ICMP may be filtered there); fix: allow echo from the controllers, or \
                 use `fabric.bmc-segments.routes`.\n\
                 Fail: no route toward the gateway, or a router on the way answering \
                 \"unreachable\"; observed names the controller, the gateway, the segment and \
                 `ping`'s own words; fix: the DPU's import of the BMC networks and the ToR's \
                 advertisement of the prefix.\n\
                 Skip: with no `managedHostBmc` segment or no site controller. A controller that \
                 cannot be reached, or has no `ping`, is an error, not a pass.\n\
                 Test: `ping` output as iputils printed it for a gateway that answers, a silent \
                 one, an address nobody holds and no route (captured in containers; a router's \
                 \"unreachable\" is written by hand); the script; the whole check over a stand-in \
                 `ssh` for the example's three controllers.",
        run: Some(bmc_gateway::run),
    },
    Check {
        id: "fabric.bmc-segments.routes",
        expected: "each control-plane DPU has a route covering every managed-host BMC segment",
        detail: "Reads: each `network.segments.managedHostBmc` segment (the BMC and DPU OOB ports \
                 of the managed hosts: NICo's services answer them through the control plane, so \
                 the replies need a route there); on each control-plane DPU over `dpuSsh`, inside \
                 the `doca-hbn` container: FRR's routing table, `show ip route [vrf <vrf>] json` \
                 (`show ipv6 route` too when a segment is IPv6). From the routes FRR has \
                 installed it works out, as the kernel would for a packet, the longest installed \
                 match for every part of each segment: the segment is split where a more specific \
                 route lies in it. A route in the RIB that FRR did not install carries nothing and \
                 does not count. With the SMN on the DPU the table is the control-plane VRF's \
                 (`vpc_<network.fnn.controlPlaneVni>`), where the datacenter's export of the BMC \
                 networks (route target 900) is imported; otherwise the default VRF's. Nothing has \
                 to be in the segment.\n\
                 Pass: installed routes that forward every part of the segment, an aggregate \
                 included; observed `sc1: 2 BMC segment prefixes routed (bgp) in VRF vpc_60020`.\n\
                 Warn: only the default route carries the segment, or a route covers only part of \
                 it: the traffic may arrive, but not by the route the datacenter was to advertise; \
                 fix: advertise the BMC segment prefixes to the DPU.\n\
                 Fail: no installed route at all, not even a default; the longest installed match \
                 of any part of the segment is a discard route (a blackhole, reject or prohibit \
                 route, or a next hop FRR marks `unreachable`), whether it covers the segment or \
                 only a piece of it (forwarding routes that cover everything the discard would \
                 have taken do not fail); or a route in the RIB for the segment that was not \
                 installed (its next hop is not resolved) with no installed route more specific \
                 than the default; observed names the controller's DPU and the segment; fix: the \
                 datacenter's export and the DPU's import of the BMC networks, or the ToR's \
                 advertisement.\n\
                 Skip: with `no DPU`, with no `managedHostBmc` segment, or when no controller \
                 states `dpuSsh` (a controller without it is deferred in the others' result). A DPU \
                 that cannot be read, or a VRF it does not have (FRR's words are in the error), is \
                 an error, not a pass. A table too large for the output limit is unreadable JSON \
                 and is reported as an error.\n\
                 Test: FRR's output as FRR 9.1 printed it for an address under an aggregate, one \
                 only the default route covers, one nothing covers, and a VRF it does not have \
                 (captured in a container; the BGP-learnt protocol is not, only static and kernel \
                 routes; a table with several prefixes is built from the same entry shape); the \
                 judge over a covering route, the default, a partial cover, none, a blackhole, a \
                 reject route, an `unreachable`-only next hop and a route that is not installed; \
                 the longest installed match over an uninstalled more specific route, a discard \
                 beside a forwarding route, a discard under an aggregate with and without \
                 forwarding exceptions, and a discard of the segment's own prefix; the whole check \
                 over a stand-in `ssh` for the example's three controllers.",
        run: Some(bmc_routes::run),
    },
    Check {
        id: "fabric.evpn.peering",
        expected: "EVPN peering per the decision: a session to each ToR with EVPN routes received, or each route server answering",
        detail: "Reads: the `evpn-overlay-peering` decision; on each control-plane DPU over \
                 `dpuSsh`, inside the `doca-hbn` container: with `ToR peering`, FRR `show bgp \
                 summary json` for the EVPN family of the uplink peers (`p0_if`, `p1_if`, or the \
                 ports `siteControllers[].uplinks` lists); with `Route servers`, `route_servers` \
                 from the NICo TOML and a TCP connect to each on port 179 from the container \
                 (a container without `timeout` or `bash` is a probe that could not run, an \
                 error, not a refused connection). \
                 The control-plane DPUs do not peer with route servers (their startup \
                 configuration has none; NICo configures the managed DPUs), so what can be shown \
                 before NICo is that each server answers on the BGP port from the DPU's network \
                 position, not that a session exists.\n\
                 Pass: `ToR peering`: every uplink has an EVPN session Established that has \
                 received EVPN routes (FRR counts every EVPN route type, the type 5 routes of \
                 the L3 VNI among them); observed `sc1: EVPN sessions Established: p0_if (12 \
                 routes received), p1_if (12 routes received)`. `Route servers`: at least two \
                 listed, and each DPU connects to every one; observed `sc1: 2 route servers \
                 accept TCP 179`.\n\
                 Fail: a peer with no EVPN session, a session not Established (named), one \
                 Established that received nothing, fewer than two distinct route servers listed, or a \
                 route server that does not accept the connection (named); fix: the ToR's EVPN \
                 address family toward the DPU, or the route servers' reachability and \
                 listener.\n\
                 Skip: with `no DPU`, or when no controller states `dpuSsh` (a controller \
                 without it is deferred in the others' result). A DPU that cannot be read is an \
                 error, not a pass; so is a `route_servers` entry that is not an address.\n\
                 Test: FRR's summary as FRR 9.1 printed it (captured in two containers) for \
                 each session state, and written by hand for EVPN routes received (the \
                 containers cannot carry a type 5 route: no VRF device); the probe's parsing; \
                 the whole check over a stand-in `ssh` for each option.",
        run: Some(evpn_peering::run),
    },
    Check {
        id: "fabric.loopback.filter",
        expected: "the loopback filter rejects a test prefix outside the allowed set",
        detail: "Reads: on the DPU over `dpuSsh` or from media, the FRR prefix lists and route \
                 maps applied to the uplink sessions; `forgeDpuLoopbackPrefix` and the allowed \
                 set; a test prefix outside it.\n\
                 Pass: the filter rejects the test prefix and permits the loopback prefix (a dry \
                 evaluation of the route map, or a test static advertised and checked with \
                 `advertised-routes`); observed `test prefix 192.0.2.0/24 rejected; loopback /26 \
                 permitted`.\n\
                 Fail: the test prefix permitted, or the loopback prefix rejected; fix: the \
                 prefix list.\n\
                 Skip: when `no DPU`.\n\
                 Test: fixture prefix lists; cases: the correct list passes; a permit-any list \
                 fails; the loopback prefix missing from the list fails naming it.",
        run: None,
    },
    Check {
        id: "fabric.default-route",
        expected: "each site controller has a default route via the next hop the plan states and each control-plane DPU's FRR a default route learnt the way the plan says",
        detail: "Reads: `network.defaultRoute` (`bgp` or `static`); on each site controller over \
                 SSH to its `hostName`: `ip -j route show default`; on each control-plane DPU \
                 over `dpuSsh`, inside the `doca-hbn` container found with `crictl`: `vtysh -c \
                 'show ip route 0.0.0.0/0 json'` (the DPU's user needs `sudo` for `crictl`). \
                 The host's next hop must be the DPU end of its control-plane /31 \
                 (`forgeControlPlanePrefix`), or with `no DPU` the admin segment's gateway; the \
                 host's own route is static whichever mechanism is stated, so only the next hop \
                 is judged there. On the DPU the protocol of the route FRR selects must be the \
                 mechanism.\n\
                 Pass: every host's lowest-metric default (or a multipath default holding it) \
                 goes via that next hop and every DPU selects a default of the stated protocol; \
                 observed `3 site controllers: default route via the DPU end of its \
                 control-plane /31; 3 DPUs: bgp default route`.\n\
                 Fail: a host without a default route or with one via another next hop (named \
                 with its interface); a DPU whose FRR has no default route, has routes but \
                 selects none, or selects one of another protocol (named); fix: the host's \
                 default route in netplan, or the BGP session and the default route the ToR \
                 advertises to the DPU.\n\
                 Warn: a multipath default that holds the next hop and others; fix: leave the \
                 DPU's next hop only.\n\
                 Skip: when `defaultRoute` is not stated or no site controller is. A controller \
                 without `dpuSsh` has its DPU listed as deferred, and with `no DPU` no DPU is read. A controller or DPU \
                 that cannot be read (no `ip`, no running `doca-hbn` container, unreadable \
                 output, a refused `sudo`, which is told from an empty container list; the error \
                 carries the first line of stderr) is an error, not a pass, and is named next \
                 to a failure when there is one. A multipath default with a member that has \
                 no gateway beside the right next hop is a warning too.\n\
                 Test: the judges over each way a host or a DPU can answer; FRR's JSON as FRR \
                 9.1 printed it for static and kernel defaults and for no route (captured in a \
                 container) and as BGP prints it (written by hand, not captured); the whole \
                 check over a stand-in `ssh` for the example's three controllers.",
        run: Some(default_route::run),
    },
    Check {
        id: "fabric.vip.return-path",
        expected: "each site controller sends the replies of every boot-path VIP back via the next hop the plan states, for every prefix the VIP serves",
        detail: "Reads: `network.serviceVips` (api, dhcp, dns, ntp, pxe), and with the `dpf` \
                 decision `Install` the DPU cluster VIP (`NICO_DPF_DPU_CLUSTER_VIP` in the setup, \
                 held by keepalived or advertised by MetalLB; it is not in `serviceVips`), \
                 looked up toward the admin prefix only; the prefixes the VIPs \
                 must answer (`network.segments.admin`, each `network.segments.hostInband`, each \
                 `network.segments.managedHostBmc`, whose BMCs and DPU OOB ports ask nico-dhcp, \
                 nico-dns and nico-ntp through the segment's relay, each \
                 `network.forgeOverlayPrefixes`), with one address in each other than its \
                 gateway; on each site controller over SSH to its `hostName`, one script: `ip -j \
                 route get <address> from <VIP> iif lo` for every IPv4 VIP and IPv4 prefix (the \
                 control plane has no IPv6, and the next hop of the plan is one IPv4 address, so \
                 an IPv6 reply is not looked up and the result names how many), `ip -j rule \
                 show`, and `rp_filter` for `all` and every \
                 interface. The lookup is made as for a forwarded packet, so it answers for a VIP \
                 the host does not hold (MetalLB advertises its VIPs without putting them on an \
                 interface) and honours an `ip rule from <VIP>`; without `iif lo` the kernel \
                 refuses such a VIP with \"Network unreachable\". A VIP that is local to the \
                 host (an address of an interface, or a `local` route that covers it) is refused \
                 in that form with \"Invalid argument\", so a lookup that fails is asked again \
                 without `iif lo`, and whichever answers is judged. The next hop the plan states \
                 is the DPU end of the controller's control-plane /31 \
                 (`forgeControlPlanePrefix`), or with `no DPU` the admin segment's gateway, \
                 except that with `no DPU` the controller is on the admin segment, so a reply \
                 to an address of the admin prefix leaves directly, with no gateway.\n\
                 Pass: for every VIP and prefix the reply leaves via that next hop; observed `3 \
                 site controllers, 8 VIPs, 5 prefixes (40 replies): every one leaves via the DPU \
                 end of its control-plane /31`.\n\
                 Warn: strict reverse-path filtering on an interface the replies leave by (the \
                 larger of `all` and the interface's own setting is 1), which drops a reply from \
                 a VIP the host does not hold; fix: set it to 2 or 0.\n\
                 Fail: a reply that leaves by another interface or next hop, or directly on a \
                 link, or finds no route in either form of the lookup (observed gives both errors \
                 when they differ); observed names the controller, the VIP, the prefix, \
                 the interface and next hop found, and the `ip rule` that sends the VIP's \
                 traffic to another table when there is one; fix: the host default route or its \
                 static route in netplan, or that rule. A controller that cannot be reached is \
                 named next to a failure, and alone is an error, not a pass.\n\
                 Skip: when no IPv4 VIP shares an address family with a prefix it must answer, or \
                 when no site controller is stated.\n\
                 Limit: it proves the controller's own routing only. The DPU's and the ToR's \
                 route imports stay with the EVPN checks. An `externalTrafficPolicy: Cluster` \
                 Service, which can answer from another node, is not read before Kubernetes \
                 exists.\n\
                 Test: the judge over answers of a controller (a default via the DPU passes; a \
                 second interface with a more specific route fails naming it; a diverting rule is \
                 named; strict `rp_filter` warns, and the larger of `all` and the interface's \
                 counts; a prefix with no route fails; a missing lookup is not a pass; with no \
                 DPU a direct reply passes for the admin prefix only); the \
                 script over a stand-in `ssh`; the whole check over the example site with an \
                 unreachable controller; the DPU cluster VIP looked up only with DPF, its \
                 diverted reply named, and no lookup for a missing or non-address value; a reply toward \
                 a `managedHostBmc` segment looked up at a non-gateway address and named when it \
                 leaves another way.",
        run: Some(return_path::run),
    },
    Check {
        id: "fabric.bgp.leaf-password",
        expected: "the leaf BGP session password establishes to each leaf",
        detail: "Reads: whether the DPUs were built with a leaf password \
                 (`installWithLeafPassword` in the control-plane DPU site yaml; the password is \
                 never in a file, so it is not read or asked for); on each control-plane DPU \
                 over `dpuSsh`, inside the `doca-hbn` container: FRR `show bgp neighbors json`, \
                 which says whether a session has a password in force without printing it.\n\
                 Pass: the session of every uplink (`p0_if`, `p1_if`, or the ports \
                 `siteControllers[].uplinks` lists) Established with the password in force; \
                 observed `sc1: p0_if, p1_if Established with the password in force`.\n\
                 Fail: a session not Established with the password set (it differs from the \
                 leaf's, or the leaf does not answer), not Established with none in force, \
                 Established with none in force though one is configured, or an uplink FRR has \
                 no neighbour for; observed names the uplink and the state; fix: make the \
                 password the leaf enforces the one the DPUs were built with.\n\
                 Skip: when `installWithLeafPassword` is not true, with `no DPU`, or when no \
                 controller states `dpuSsh` (a controller without it is deferred in the others' \
                 result). A DPU that cannot be read is an error, not a pass.\n\
                 Test: FRR's neighbour JSON as FRR 9.1 printed it with a password in force, a \
                 differing one, none, and the peer gone (captured in two containers); the whole \
                 check over a stand-in `ssh` for the example's three controllers.",
        run: Some(leaf_password::run),
    },
    Check {
        id: "fabric.dns.resolution",
        expected: "the API name resolves to the API VIP and, with External DNS, the .forge names to their VIPs, from a site controller through the site's resolver",
        detail: "Reads: `network.nameServer` as the resolver; `site.apiHostname` and \
                 `network.serviceVips.api`; with the decision `External DNS`, the `.forge` names \
                 NICo's services answer to (the list `config.helm-prereqs.rules` checks the \
                 built-in unbound for) and the VIPs `serviceVips` gives each (the NTP names may \
                 point at the site's own servers, and `carbide-static-pxe.forge`, Scout's stock \
                 fallback, only has to resolve if the site uses it: a mismatch or a missing record \
                 there is a warning); with `dpf` `Install`, the host of `hosts.registryHost.url` \
                 when it is a name, and the hosts of the DPF helm repositories \
                 (`NICO_DPF_HELM_REPO_CARBIDE`, `_OCI`, `_HTTPS`, setup.sh's default where one is \
                 unset or empty) and of `NICO_DPF_IMAGE_REPO` (default \
                 `nvcr.io/nvidia/doca/dpf-system`), each once (a name only a default gives is a \
                 warning when it does not resolve, since a site that mirrors its charts and images \
                 never uses it; one the setup states is a failure), none for an address, a value \
                 that comes from a source, or text that is not a DNS name (it reaches a shell \
                 command, so only a name does, and it is quoted). One `dig` script over SSH on the \
                 first site controller. What a host in the admin network sees is \
                 `ingest.admin-data.dns` (planned for v2.7). A name is asked for `A` and `AAAA` and \
                 the addresses of both are compared, so a planned IPv6 VIP counts and an unplanned \
                 address of either family fails; a failed `AAAA` adds no address. The command's \
                 deadline grows with the number of lookups.\n\
                 Pass: every lookup answers the expected record; observed `1 vantage point, 2 \
                 lookups through 10.10.0.11 ok; api.site1.dc1.example.net -> 10.10.126.208`.\n\
                 Warn: the reverse lookup of the API VIP has no PTR record, or only a CNAME that \
                 leads to none; fix: add it to the reverse zone. Also a `.forge` NTP name that \
                 answers other addresses than the planned VIPs, and a lookup of a name the site may \
                 not use (the static-asset fallback, a repository only a default names) that fails; \
                 fix: confirm the site uses that name, or ignore the warning.\n\
                 Fail: NXDOMAIN, SERVFAIL, REFUSED, no answer from the resolver (after two tries), \
                 an answer with no records or with no address (a CNAME that leads nowhere), or \
                 `apiHostname` (or a `.forge` name) resolving to other addresses than the plan (not \
                 the NTP names or the static-asset fallback); observed names the query, the vantage \
                 point and both the answer and the expectation; fix: the records of the resolver.\n\
                 Skip: never. The `.forge` lookups are left out with the built-in unbound, whose \
                 records do not exist before `setup.sh`. A site controller without `dig` is an \
                 error, not a pass.\n\
                 Test: `dig` output captured from a Linux host against a local resolver (answers, \
                 PTR, REFUSED, NXDOMAIN, no server); the judge over each way a lookup can answer; \
                 the queries each decision adds; the repository names read from the setup \
                 (defaults, an address, a source, one host named three ways); the whole check over \
                 a stand-in `ssh` with a wrong address, an unplanned `AAAA`, a missing PTR; both \
                 families compared; the deadline.",
        run: Some(dns::run),
    },
    Check {
        id: "fabric.dns.api-name",
        expected: "the API name resolves to the API VIP on every host the command-line tools run on",
        detail: "Reads: `site.apiHostname` and `network.serviceVips.api`; on the host `nico-pre` \
                 runs on, and on each site controller over SSH to its `hostName`, `getent ahosts` \
                 of the name: the host's own lookup, the one a command-line tool makes there \
                 (`/etc/hosts`, then the resolver the host is set to use, which need not be \
                 `network.nameServer`). `fabric.dns.resolution` asks `network.nameServer` \
                 directly from one site controller, so it says whether the site's resolver holds \
                 the record; this check says whether each host the tools run on gets it. The \
                 name need not resolve outside the site. Where an answer comes from is not looked \
                 at: an entry in a host's `/etc/hosts` makes the tools work there and passes. The \
                 name is given to the lookup as an argument, and the lookup is ended after 20 \
                 seconds where the host has `timeout`.\n\
                 Pass: every host answers the API VIP and no other address; observed `4 hosts \
                 resolve `api.site1.dc1.example.net` to 10.10.126.208: the host nico-pre runs on, \
                 site controller sc1, ...`.\n\
                 Fail: a host where the name does not resolve, resolves to another address or to \
                 one beside the VIP, or where the lookup did not finish; observed names each host \
                 and what it answered, then the hosts that resolve the name (`resolves to \
                 10.10.126.208 on: site controller sc3`); fix: a record in the DNS that host \
                 uses, or an entry in its `/etc/hosts`.\n\
                 Skip: never. A host that cannot be asked (no SSH, no `getent`) is an error, not \
                 a pass; beside a failure it is named.\n\
                 Test: the script's output as glibc 2.36 printed it in a container (one address, \
                 two, no such name) and the forms not captured (IPv6, a lookup that was ended, no \
                 `getent`); the judge; the whole check over a stand-in `ssh` for the example's \
                 three site controllers; the script run as written with a stand-in `getent`.",
        run: Some(api_name::run),
    },
    Check {
        id: "fabric.dns.forge-names",
        expected: "on an installed site, the built-in unbound answers every .forge name with the address the site definition gives it",
        detail: "Reads: `network.serviceVips.unbound` as the resolver (the address the machines \
                 take from DHCP), and `serviceVips.api`, `pxe` and `ntp`; the eight `.forge` names \
                 `config.helm-prereqs.rules` checks the values of the built-in unbound for. One \
                 `dig` script over SSH on the first site controller asks the unbound VIP for the \
                 `A` and `AAAA` records of each name: the control plane's view, the script and \
                 the reading of `fabric.dns.resolution`. A host's network boot needs the names: \
                 iPXE fetches Scout from `carbide-pxe.forge`, Scout calls `carbide-api.forge`, and \
                 its loader fetches the root filesystem from `carbide-static-pxe.forge` unless the \
                 site hands out a PXE service URL, so here that name must resolve (in \
                 `fabric.dns.resolution` its absence is a warning). `carbide-api.forge` and \
                 `nico-api.forge` must answer the API VIP alone, `carbide-pxe.forge` and \
                 `nico-pxe.forge` the PXE VIP alone, `unbound.forge` the unbound VIP alone. \
                 `carbide-static-pxe.forge`, `carbide-ntp.forge` and `nico-ntp.forge` must resolve, \
                 and an address other than the PXE VIP or the NTP VIPs is a warning: the site may \
                 point them at servers of its own. `otel-receiver.forge`, `socks.forge` and \
                 `mqtt.forge` are not asked: the site definition holds no address for them. \
                 The records exist once `setup.sh` has deployed unbound with Core, so the check \
                 needs `--scope core-installed`. What a managed host or its DPU resolves is for \
                 the `ingest` checks.\n\
                 Pass: every name answers as planned; observed `8 names resolve through \
                 10.10.126.202 to their VIPs, asked from site controller sc1`.\n\
                 Warn: a name the site may serve itself answers another address; observed \
                 `carbide-ntp.forge: answers 192.0.2.5, the planned VIPs are ...`.\n\
                 Fail: a name that does not resolve, or one that answers an address other than \
                 its VIP; observed names each (`carbide-pxe.forge: answers 10.10.126.199, expected \
                 10.10.126.197`, `carbide-static-pxe.forge: NXDOMAIN`); fix: the `localData` list \
                 of the `unbound` block in the Core values file, then `setup.sh` again. A resolver \
                 that answers no lookup is one finding (`the built-in unbound at 10.10.126.202 did \
                 not answer site controller sc1`).\n\
                 Skip: the decision `External DNS` (`fabric.dns.resolution` asks that resolver \
                 for the names before the installation); no `serviceVips.unbound` stated; no \
                 site controller to ask from. A site controller that cannot be reached, or has \
                 no `dig`, is an error.\n\
                 Test: the names against the list in `config`; the whole check over a stand-in \
                 `ssh` for the example (as planned, a wrong VIP, a missing record, a site's own \
                 servers, a silent resolver); the errors; the skips. The reading of `dig` output \
                 is tested with `fabric.dns.resolution`.",
        run: Some(dns::forge_names::run),
    },
    Check {
        id: "fabric.ntp.sync",
        expected: "every NTP server answers from a site controller with a synchronised stratum and an offset under a second",
        detail: "Reads: `network.ntpServers`; a short `python3` program over SSH on the first site \
                 controller sends an SNTP client packet to UDP port 123 of each server and prints \
                 the stratum, the leap indicator, the mode and the offset it computes from the four \
                 timestamps. No NTP package is needed on the controller. The offset is measured \
                 against the controller's own clock, so a controller with a wrong clock shows every \
                 server as off. What a host in the admin network sees is `ingest.admin-data.ntp` \
                 (planned for v2.7).\n\
                 Pass: each server answers from the site controller with stratum 1 to 15, a leap \
                 indicator other than 3 and an offset under one second; observed `2 servers from 1 \
                 vantage point: stratum 2 to 3, largest offset 10 ms`.\n\
                 Fail: no answer to two tries of 2 seconds each (the command's deadline grows with \
                 the number of servers, 4 seconds each, at least 30), stratum 16 or leap indicator \
                 3 (unsynchronised), stratum 0 (a kiss-o'-death reply), a reply that is not from a \
                 server, or an offset of a second or more; observed names the server, the vantage \
                 point and the reason; fix: the NTP source, its reachability on UDP 123, or the \
                 clock of the site controller.\n\
                 Skip: when `ntpServers` is empty. A site controller without `python3` is an error, \
                 not a pass.\n\
                 Test: the real query program against a one-shot SNTP responder on localhost with \
                 set stratum, leap indicator and offset (skipped where `python3` is not installed), \
                 including a lost first datagram asked again; the judge over each way a server can \
                 answer; the whole check over a stand-in `ssh` with an unsynchronised server, a \
                 large offset and a missing `python3`.",
        run: Some(ntp::run),
    },
    Check {
        id: "fabric.registry.tls",
        expected: "the registry's TLS handshake succeeds from a site controller",
        detail: "Reads: `hosts.registryHost` (`url`, and `caSource` when it is a `file:`); the \
                 `dpf` decision. One `curl` on the first site controller (its own configuration \
                 file and proxy settings are not used) asks the registry for \
                 `/v2/`, verifying against the CA of `caSource`, sent on stdin and written to a \
                 temporary file that is removed (the controller's own bundle when no `caSource` is \
                 stated). Whether a DPU's network reaches the registry is \
                 `ingest.admin-dpu-data.registry-tls` (planned for v2.7).\n\
                 Pass: the handshake completes with a chain to the CA and `/v2/` answers 200 or \
                 401; observed `registry.site1:5000 from site controller sc1: TLS ok, /v2/ answered \
                 401`.\n\
                 Warn: TLS is fine but `/v2/` answers another status (the name may reach another \
                 service).\n\
                 Fail: the name does not resolve, no connection (refused, no route, timed out), the \
                 handshake fails, or the certificate is not trusted (observed names the subject and \
                 issuer the registry presented); fix: the DNS, the route, or `caSource`.\n\
                 Skip: when `dpf` is not `Install` (no DPU pulls images); with no \
                 `hosts.registryHost`; a registry given as `http://`. A `caSource` that is not a \
                 readable `file:` PEM is an error.\n\
                 Test: curl 8.14 output captured against a local TLS server with a throwaway CA \
                 (trusted 401 and 404, an untrusted CA, a certificate for another name, refused, an \
                 unresolvable name, a port without TLS); the script run here with a stand-in `curl` \
                 to prove the CA arrives on stdin and the file is removed; the whole check over a \
                 stand-in `ssh`.",
        run: Some(registry_tls::run),
    },
    Check {
        id: "fabric.dpf.bfb-registry",
        expected: "with DPF installed, the BFB registry answers over HTTP from a site controller",
        detail: "Reads: with `dpf` `Install`, the registry's address as the DPF provisioning \
                 controller builds it: with NICo's setup (a Redfish install and no load-balancer \
                 address) `http://<host IP of the `bfb-registry` Pod's node>:<NodePort of the \
                 `bfb-registry` Service>`, or the `registry.loadBalancerAddress` of the \
                 `DPFOperatorConfig` when it sets one. Three `kubectl` reads over SSH on the first \
                 site controller that can list the `DPFOperatorConfig` (its user needs a \
                 kubeconfig), in `dpf-operator-system`. The DPF controller has the DPU's BMC \
                 download the BFB and `bf.cfg` over plain HTTP from that address, and the DPU \
                 install its `dpu-agent` package from it under `/deb/`; `GET \
                 <address>/deb/Packages`, the file `apt` reads, from the first site controller with \
                 `curl` (5 seconds to connect, 15 in all; an `https://` load balancer address is \
                 asked with the certificate not verified). That the DPU's BMC and the DPU reach it \
                 is `ingest.mh-dpu-oob.bfb-registry` (planned for v2.7). The BFB itself is not \
                 fetched: it exists only once Core has created the `BFB` object.\n\
                 Pass: it answers 200; observed `1 vantage point fetches \
                 http://10.10.60.11:30755/deb/Packages (200); address read from sc1`.\n\
                 Warn: an answer other than 200 (another service may hold the address); fix: \
                 confirm the address is the registry's.\n\
                 Fail: no connection from the site controller (refused or unreachable, timed out, \
                 the name did not resolve; observed names the site controller, curl's message and \
                 the address); or no registry: the `bfb-registry` Service has no NodePort, or its \
                 Pod no host IP, or the load balancer address is not a plain `http://` or \
                 `https://` address; fix: the route from the site controller to the registry's node \
                 (or load balancer), a firewall closing the NodePort range (30000-32767 by \
                 default), or the DPF provisioning controller's pods.\n\
                 Skip: when `dpf` is not `Install`. Run without `--scope dpf-installed` it is \
                 deferred (before `setup.sh` phase 5b there is no registry). No site controller \
                 that can run `kubectl`, or a site controller without `curl`, is an error, not a \
                 pass.\n\
                 Test: `curl` 8.14 output captured against a local HTTP server (200, 404, refused, \
                 timed out, a name that does not resolve); `kubectl`'s reads written by hand, since \
                 no DPF cluster was available to capture them (the read script run here with a \
                 stand-in `kubectl`); the address from the cluster in each case (NodePort and host, \
                 an IPv6 node, a load balancer, no Service, no NodePort, no Pod, shell syntax \
                 refused); the whole check over a stand-in `ssh`, including a controller without \
                 `kubectl` passed over for the next.",
        run: Some(bfb_registry::run),
    },
    Check {
        id: "fabric.dpf.cluster-vip",
        expected: "with DPF installed, the endpoint the DPU cluster is joined at answers from a site controller",
        detail: "Reads: with `dpf` `Install`, the DPU cluster's control plane, a Kamaji \
                 `TenantControlPlane` whose address is the `DPUCluster`'s keepalived VIP \
                 (`clusterEndpoint.keepalived.vip`) and whose port is the NodePort of the \
                 `kube-apiserver` port of the Service named like the `DPUCluster` (not 6443): the \
                 DPU's `kubeadm join` goes to that `<VIP>:<NodePort>`. Three `kubectl` reads over \
                 SSH on the first site controller that can list the `DPUCluster`s, in \
                 `dpf-operator-system` (its user needs a kubeconfig); then, from the first site \
                 controller, `curl -k` for `https://<VIP>:<NodePort>/version` (5 seconds to \
                 connect, 15 in all), the certificate not verified. That a DPU reaches it is \
                 `ingest.mh-dpu-oob.dpu-cluster` (planned for v2.7).\n\
                 Pass: the handshake completes and the API server answers any HTTP status (it \
                 answers an anonymous request 401 or 403); observed `site controller sc1 reaches \
                 https://10.10.126.204:31342: TLS completes, the API server answered 401; endpoint \
                 read from sc1`.\n\
                 Fail: no connection (refused or unreachable, timed out) or no TLS handshake \
                 (observed names the vantage point, curl's message and the endpoint); or no \
                 endpoint: no `DPUCluster`, more than one, no keepalived VIP, a VIP that is not an \
                 address, or no `kube-apiserver` NodePort; fix: the route from the site controller \
                 to the VIP, keepalived not holding the VIP, a firewall closing the NodePort range \
                 (30000-32767 by default), or the DPF cluster manager's pods.\n\
                 Skip: when `dpf` is not `Install`. Run without `--scope dpf-installed` it is \
                 deferred (before `setup.sh` phase 5b there is no DPU cluster). No site controller \
                 that can run `kubectl`, or a site controller without `curl`, is an error, not a \
                 pass.\n\
                 Test: `curl` 8.14 output captured against a local TLS server (an answer, a plain \
                 HTTP port, refused, timed out); `kubectl`'s reads written by hand, since no DPF \
                 cluster was available to capture them (the read script run here with a stand-in \
                 `kubectl` to prove the name it reads is the one the next reads ask for); the \
                 endpoint from the cluster in each case; the whole check over a stand-in `ssh`, \
                 including a controller without `kubectl` passed over for the next.",
        run: Some(cluster_vip::run),
    },
    Check {
        id: "fabric.dhcp.api-path",
        expected: "a relayed DHCP request from a site controller reaches the NICo DHCP server, and its hook reaches the NICo API",
        detail: "Reads: `serviceVips.dhcp`; the first site controller sends DHCPDISCOVERs to that \
                 address on UDP 67 with `python3` (standard library only; it uses source port 67 \
                 when it may and any port when not), as a relay agent would: hops 1 and Option 82, \
                 each from its own locally administered MAC. Two steps, which tell a DHCP server \
                 the packet did not reach from one whose hook cannot reach the API. Step 1: one \
                 packet whose vendor class (option 60) is not valid UTF-8. The hook rejects it \
                 before it calls the API and logs \"Invalid UTF-8 byte string for vendor_class\" at \
                 once, with the index of the first bad byte. The packet's vendor class turns bad at \
                 an index of its own (a number from 1 to 200, the bad bytes placed after that many \
                 good ones), so a line with that index in the `nico-dhcp` pod's log in \
                 `nico-system` (read with `kubectl` on the first site controller that can read \
                 the pods' logs, counted before the packet and after it, both from one instant: \
                 a minute before the first read, by the controller's clock) shows this packet \
                 reached the server. A packet that leaves no such line is reported and goes no \
                 further. Step 2, once the server was reached: two packets with a relay address \
                 `giaddr`, the first of `192.0.2.1`, `198.51.100.1` and `203.0.113.1` (the \
                 documentation blocks) that no segment of the site definition contains (Core would \
                 allocate for a segment that does); the site definition is the only source, since \
                 that the Core TOML agrees with it is for `nico-pre config` (`config.consistency.\
                 prefixes`), and a segment made in Core after bootstrap, through the API, is not \
                 seen, so this step assumes none holds a documentation address. When all three \
                 addresses are inside site-definition segments it is an error and nothing is \
                 sent. The hook \
                 calls the API, the API refuses \
                 the request (\"No network segment defined for relay addresses\") and the hook \
                 drops it, so no address is allocated and no interface is created; nothing is sent \
                 back. The log is read, waiting up to 15 seconds (the hook's API client waits up to \
                 5 seconds for the name and 5 for the connection) until each MAC has its line: the \
                 hook's \"Error getting info back from the machine discovery\" line, which carries \
                 the API's gRPC status.\n\
                 Pass: the first packet left its line, and every second-step packet's line \
                 carries a status that is not a failure to get through (any but `Unavailable`, \
                 `DeadlineExceeded`, `Unauthenticated` or `PermissionDenied`); observed `2 packets \
                 from 1 vantage point reached the DHCP server at 10.10.126.194 and its hook reached \
                 the API (pod/nico-dhcp-68b588d8dc-7gkt2: Internal Internal error: No network \
                 segment defined for relay addresses: [192.0.2.1]); logs read from sc1`.\n\
                 Warn: one of the two second-step packets has no answer from the API (a lost \
                 datagram is possible); or neither has one within 15 seconds: two lost datagrams \
                 and a hook stuck on the API look the same, so the API is not blamed without a line \
                 from the hook.\n\
                 Fail: the first packet left no line with its index (it never reached the server; observed \
                 names the site controller and the VIP; fix: the route from the site controller to \
                 the VIP on UDP 67, `fabric.vip.return-path`, and that `nico-dhcp` runs); the \
                 server received the packets but its hook could not reach the API (a transport, TLS \
                 or timeout error in the line, or one of the statuses above; observed names the \
                 site controller, the pod and the error; fix: the DHCP pod's DNS, route, network \
                 policy or certificate toward `nico-api`); or no `nico-dhcp` pod exists.\n\
                 A controller that lists the pods but is denied their logs is passed over for the \
                 next one, not read as a pod with no lines. Skip: `serviceVips.dhcp` is an IPv6 \
                 address. Run without `--scope core-installed` it is deferred (before `setup.sh` \
                 phase 6 there is no DHCP server). No controller that can run `kubectl`, or a site \
                 controller without `python3` or that cannot send its packets, is an error, not a \
                 pass.\n\
                 Step 1's line is matched to its packet by the index in it and step 2's by the MAC, \
                 so other traffic to the DHCP server does not count for the packet; a pod restart \
                 or a log rotation between the send and the read can still hide the line, which is \
                 reported as a packet that did not arrive. The marker is not unique to a run: two runs \
                 against the same DHCP server at the same moment that picked the same marker (one \
                 in 200) could count each other's line, so run one at a time. With more packets \
                 than markers (200) the markers are used again in turn.\n\
                 It does not show that a segment's own relay exists or is configured: the packet \
                 starts at the site controller, not in the segment, and a real segment's relay \
                 address would make NICo allocate. It shows the DHCP server, the hook and the API \
                 reach each other, and the path from the site controller to the VIP (a controller \
                 that holds the VIP, or runs the DHCP pod, may send it without leaving the node).\n\
                 Test: the hook's log lines as they were captured on a running NICo (the API \
                 refusing a relay address; a request with an invalid vendor class); the lines for a \
                 hook that cannot get through written by hand; the sender run here against a local \
                 socket in both modes to prove the packet it builds (relay fields, MAC, Option 82, \
                 the vendor class); the whole check over a stand-in `ssh` that counts the lines of \
                 step 1 and answers step 2, with each outcome (all reached, an API that cannot be \
                 reached, a hook that logs no line, no packet reached) and the order of the sends.",
        run: Some(dhcp_api_path::run),
    },
    Check {
        id: "fabric.dhcp.api-placement",
        expected: "the NICo DHCP pods and the NICo API pods do not all run on one node, so the DHCP-to-API path crosses the pod network between nodes",
        detail: "Reads: with `kubectl` on the first site controller that can list the pods, the \
                 running pods of `nico-system` with the node each runs on, the nodes of the ready \
                 endpoints of the `nico-api` Service (a pod that is running and not ready serves \
                 nothing), and the nodes of the cluster with whether each takes new pods. A DHCP \
                 pod (`nico-dhcp`) reaches the API through the `nico-api` Service; when every ready \
                 endpoint of the Service is on the node of the DHCP pod, that path never leaves the \
                 node, and a fault in the pod network between nodes stays hidden until a reschedule \
                 separates the pods. It only reads: it never moves a pod.\n\
                 Pass: every ready endpoint is on a node other than the DHCP pods', so the path \
                 crosses nodes; observed `every ready nico-api endpoint is on a node other than the \
                 DHCP pods', so the path from a DHCP pod to the API crosses nodes (nico-dhcp: \
                 nico-dhcp-68b588d8dc-7gkt2@sc1; nico-api endpoints on: sc2); read from sc1`. When \
                 some endpoints are on a DHCP pod's own node a request can be served locally, and \
                 the pass says the path can cross nodes, not that a run did.\n\
                 Warn: a DHCP pod and every ready endpoint are on one node, so \
                 `fabric.dhcp.api-path` tested a path that never left it; fix: first confirm \
                 another node takes the API pod, then the steps, with the real names: cordon the \
                 node, `rollout restart` the Deployment (under the default rolling update the old \
                 pod keeps serving until the new one is ready), `rollout status` with a timeout \
                 and, if it times out, `rollout undo` and uncordon, run `fabric.dhcp.api-path` and \
                 this check again, uncordon. With no other node that takes pods the steps are not \
                 printed.\n\
                 Fail: no running `nico-dhcp` pod, or no ready `nico-api` endpoint. Endpoints that \
                 cannot be read are an error: placement could not be established.\n\
                 Skip: no site controller stated; the cluster has one node. Run without `--scope \
                 core-installed` it is deferred (before `setup.sh` phase 6 there are no NICo pods). \
                 No controller that can run `kubectl` is an error, not a pass.\n\
                 Test: the pod listing parsed (only running pods with a node count; a finished \
                 migration job does not); each outcome (different nodes, endpoints on both, one \
                 node, a pod that is running and not ready, a cordoned cluster, a node list that \
                 cannot be read, a missing DHCP pod or endpoint) and the steps printed with the \
                 real names; the whole check over a stand-in `ssh`.",
        run: Some(dhcp_api_placement::run),
    },
];

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fixture::Example;
    use crate::probe::{self, Runner};

    fn ids(rows: &[Row]) -> Vec<&str> {
        rows.iter().map(|r| r.id.as_str()).collect()
    }

    /// With a scope the checks outside it are one deferred result each, naming the scope, and the
    /// ones inside run.
    #[test]
    fn a_scope_defers_the_checks_outside_it() {
        let example = Example::new();
        example.with_ctx(|ctx| {
            let all: Vec<&str> = CHECKS.iter().map(|c| c.id).collect();
            for scope in [Scope::DpfInstalled, Scope::CoreInstalled] {
                // The checks of the scope are skipped by name so none runs a process here; the
                // hostname check runs in every scope, so it is skipped too.
                let mut skip: Vec<String> = scope.checks().iter().map(|c| c.to_string()).collect();
                skip.push(HOSTNAME_CHECK.to_string());
                let rows = with_test_scope(Some(scope), || run(ctx, &[], &skip));
                let want: Vec<&str> = all
                    .iter()
                    .copied()
                    .filter(|id| !scope.checks().contains(id) && *id != HOSTNAME_CHECK)
                    .collect();
                assert_eq!(ids(&rows), want, "{}", scope.name());
                for r in &rows {
                    assert_eq!(r.status, Status::Skip, "{}", r.id);
                    assert_eq!(
                        r.observed,
                        format!("deferred: outside --scope {}", scope.name()),
                        "{}",
                        r.id
                    );
                }
            }
            // Every check a scope names exists.
            for scope in [Scope::DpfInstalled, Scope::CoreInstalled] {
                for id in scope.checks() {
                    assert!(all.contains(id), "{id} is not a fabric check");
                }
            }
        });
    }

    /// `--only` selects among the checks of the scope; one the scope leaves out is an error that
    /// says so, and no deferred results are added for what was not asked for.
    #[test]
    fn only_inside_a_scope() {
        let example = Example::new();
        example.with_ctx(|ctx| {
            // Over an `ssh` that always fails, so the check inside answers with an error and no
            // process leaves this host.
            let failing = Runner::default().with_ssh_program("false");
            let inside = vec!["fabric.dhcp.api-placement".to_string()];
            let rows = probe::with_test_runner(failing.clone(), || {
                with_test_scope(Some(Scope::CoreInstalled), || run(ctx, &inside, &[]))
            });
            assert_eq!(ids(&rows), ["fabric.dhcp.api-placement"]);
            assert_eq!(rows[0].status, Status::Error);

            let outside = vec!["fabric.vip.return-path".to_string()];
            let rows = with_test_scope(Some(Scope::DpfInstalled), || run(ctx, &outside, &[]));
            assert_eq!(ids(&rows), ["fabric.vip.return-path"]);
            assert_eq!(rows[0].status, Status::Error);
            assert_eq!(rows[0].observed, "outside --scope dpf-installed");

            // One of each: the error and the check that runs.
            let both = vec![
                "fabric.vip.return-path".to_string(),
                "fabric.dhcp.api-placement".to_string(),
            ];
            let rows = probe::with_test_runner(failing, || {
                with_test_scope(Some(Scope::CoreInstalled), || run(ctx, &both, &[]))
            });
            assert_eq!(
                ids(&rows),
                ["fabric.vip.return-path", "fabric.dhcp.api-placement"]
            );

            // A misspelt id is the harness's error, scope or not.
            let unknown = vec!["fabric.nope".to_string()];
            let rows = with_test_scope(Some(Scope::DpfInstalled), || run(ctx, &unknown, &[]));
            assert_eq!(ids(&rows), ["fabric.nope"]);
            assert_eq!(rows[0].observed, "unknown check id");
        });
    }

    /// `--skip` removes a deferred result too, and without a scope the whole table runs as before.
    #[test]
    fn skip_and_no_scope() {
        let example = Example::new();
        example.with_ctx(|ctx| {
            let skip: Vec<String> = Scope::DpfInstalled
                .checks()
                .iter()
                .map(|c| c.to_string())
                .chain(["fabric.registry.tls".to_string()])
                .collect();
            let rows = with_test_scope(Some(Scope::DpfInstalled), || run(ctx, &[], &skip));
            assert!(!ids(&rows).contains(&"fabric.registry.tls"));
            assert_eq!(
                rows.len(),
                CHECKS.len() - Scope::DpfInstalled.checks().len() - 1
            );
            // No scope: the harness runs every check; those not written say so.
            let only = vec!["fabric.loopback.filter".to_string()];
            let rows = with_test_scope(None, || run(ctx, &only, &[]));
            assert_eq!(ids(&rows), ["fabric.loopback.filter"]);
            assert_eq!(rows[0].observed, "not implemented yet");
        });
    }
    /// Without a scope the whole table runs but for the checks of `dpf-installed`, which are
    /// deferred naming the scope; `--only` naming one of them is an error with the fix; with the
    /// scope they run, and the probes stay on the probe hosts the site definition states.
    #[test]
    fn the_dpf_checks_need_their_scope() {
        let example = Example::new();
        example.with_ctx(|ctx| {
            let staged = Scope::DpfInstalled.checks();
            assert_eq!(
                staged,
                ["fabric.dpf.bfb-registry", "fabric.dpf.cluster-vip"]
            );
            let all: Vec<&str> = CHECKS.iter().map(|c| c.id).collect();
            // Every other check is skipped by name, so none runs a process here.
            let skip: Vec<String> = all
                .iter()
                .filter(|id| !staged.contains(id))
                .map(|id| id.to_string())
                .collect();
            let rows = with_test_scope(None, || run(ctx, &[], &skip));
            assert_eq!(ids(&rows), staged);
            for r in &rows {
                assert_eq!(r.status, Status::Skip, "{}", r.id);
                assert_eq!(
                    r.observed,
                    "deferred: needs --scope dpf-installed (after setup.sh phase 5b, before Core)"
                );
            }

            let only = vec!["fabric.dpf.bfb-registry".to_string()];
            let rows = with_test_scope(None, || run(ctx, &only, &[]));
            assert_eq!(ids(&rows), ["fabric.dpf.bfb-registry"]);
            assert_eq!(rows[0].status, Status::Error);
            assert!(rows[0].observed.starts_with("needs --scope dpf-installed"));
            assert!(
                rows[0]
                    .fix
                    .as_deref()
                    .is_some_and(|f| f.contains("--scope dpf-installed")),
                "{:?}",
                rows[0].fix
            );

            // In the scope the two run: here over an `ssh` that always fails, so each answers
            // with an error and no process leaves this host.
            let only: Vec<String> = staged.iter().map(|id| id.to_string()).collect();
            let failing = Runner::default().with_ssh_program("false");
            let rows = probe::with_test_runner(failing, || {
                with_test_scope(Some(Scope::DpfInstalled), || run(ctx, &only, &[]))
            });
            assert_eq!(ids(&rows), staged);
            assert!(rows.iter().all(|r| r.status == Status::Error), "{rows:?}");
            // And the rest of the table is deferred, naming the scope; the hostname check, which
            // runs in every scope, is skipped here so no process runs.
            let mut skipped = only;
            skipped.push(HOSTNAME_CHECK.to_string());
            let rows = with_test_scope(Some(Scope::DpfInstalled), || run(ctx, &[], &skipped));
            assert_eq!(rows.len(), CHECKS.len() - staged.len() - 1);
            assert!(
                rows.iter()
                    .all(|r| r.observed == "deferred: outside --scope dpf-installed")
            );
        });
    }

    /// `core-installed` is its own staged scope: a run without a scope defers its check naming
    /// the scope and the stage; `--only` naming it is an error with the fix; in the scope it
    /// runs, and the rest of the table is deferred, naming the scope.
    #[test]
    fn the_dhcp_api_check_needs_the_core_scope() {
        let example = Example::new();
        example.with_ctx(|ctx| {
            assert_eq!(
                Scope::CoreInstalled.checks(),
                [
                    "fabric.dhcp.api-path",
                    "fabric.dhcp.api-placement",
                    "fabric.dns.forge-names"
                ]
            );
            assert_eq!(Scope::staged_for("fabric.dhcp.api-path"), Some(Scope::CoreInstalled));
            assert_eq!(Scope::staged_for("fabric.dhcp.api-placement"), Some(Scope::CoreInstalled));
            assert_eq!(Scope::staged_for("stage.dhcp.relay-path"), None);
            assert_eq!(Scope::staged_for("fabric.dpf.cluster-vip"), Some(Scope::DpfInstalled));
            assert_eq!(Scope::staged_for("fabric.dns.resolution"), None);

            // Every other check is skipped by name, so none runs a process here.
            let scoped = Scope::CoreInstalled.checks();
            let skip: Vec<String> = CHECKS
                .iter()
                .map(|c| c.id)
                .filter(|id| !scoped.contains(id))
                .map(str::to_string)
                .collect();
            let rows = with_test_scope(None, || run(ctx, &[], &skip));
            assert_eq!(
                ids(&rows),
                [
                    "fabric.dns.forge-names",
                    "fabric.dhcp.api-path",
                    "fabric.dhcp.api-placement"
                ]
            );
            for row in &rows {
                assert_eq!(row.status, Status::Skip);
                assert_eq!(
                    row.observed,
                    "deferred: needs --scope core-installed (after setup.sh phase 6, with Core deployed)"
                );
            }

            let only = vec!["fabric.dhcp.api-path".to_string()];
            let rows = with_test_scope(None, || run(ctx, &only, &[]));
            assert_eq!(rows[0].status, Status::Error);
            assert!(rows[0].observed.starts_with("needs --scope core-installed"));
            assert!(
                rows[0]
                    .fix
                    .as_deref()
                    .is_some_and(|f| f.contains("--scope core-installed")),
                "{:?}",
                rows[0].fix
            );

            // In the scope it runs (over an `ssh` that always fails, so it answers with an
            // error); the rest is deferred, naming the scope.
            let failing = Runner::default().with_ssh_program("false");
            let rows = probe::with_test_runner(failing, || {
                with_test_scope(Some(Scope::CoreInstalled), || run(ctx, &only, &[]))
            });
            assert_eq!(ids(&rows), ["fabric.dhcp.api-path"]);
            assert_eq!(rows[0].status, Status::Error);
            // The checks of the scope are skipped by name, so none runs a process here.
            let mut all_scoped: Vec<String> = scoped.iter().map(|c| c.to_string()).collect();
            all_scoped.push(HOSTNAME_CHECK.to_string());
            let rows = with_test_scope(Some(Scope::CoreInstalled), || run(ctx, &[], &all_scoped));
            assert_eq!(rows.len(), CHECKS.len() - scoped.len() - 1);
            assert!(
                rows.iter()
                    .all(|r| r.observed == "deferred: outside --scope core-installed")
            );
        });
    }

    /// The hostname check runs in every scope, since it explains the timeouts of the reads after
    /// it, and is not a check of any staged scope.
    #[test]
    fn the_hostname_check_runs_in_every_scope() {
        for scope in [Scope::DpfInstalled, Scope::CoreInstalled, Scope::All] {
            assert!(scope.includes(HOSTNAME_CHECK), "{}", scope.name());
            assert!(!is_outside(Some(scope), HOSTNAME_CHECK), "{}", scope.name());
        }
        assert_eq!(Scope::staged_for(HOSTNAME_CHECK), None);
        assert!(!is_outside(None, HOSTNAME_CHECK));
    }

    /// `--scope all` leaves nothing out, the staged checks included, where a run without a scope
    /// defers them and each other scope runs only its own. The staged checks run: here over an
    /// `ssh` that always fails, so each answers with an error and no process leaves this host.
    #[test]
    fn scope_all_runs_the_whole_table() {
        for check in CHECKS {
            assert!(!is_outside(Some(Scope::All), check.id), "{}", check.id);
            assert!(Scope::All.includes(check.id), "{}", check.id);
        }
        // The same checks are left out of a run without a scope, and of each narrower scope.
        assert!(is_outside(None, "fabric.dhcp.api-path"));
        assert!(is_outside(None, "fabric.dpf.cluster-vip"));
        assert!(is_outside(
            Some(Scope::DpfInstalled),
            "fabric.dhcp.api-path"
        ));

        let example = Example::new();
        example.with_ctx(|ctx| {
            let only = vec![
                "fabric.dhcp.api-path".to_string(),
                "fabric.dpf.cluster-vip".to_string(),
            ];
            let failing = Runner::default().with_ssh_program("false");
            let rows = probe::with_test_runner(failing, || {
                with_test_scope(Some(Scope::All), || run(ctx, &only, &[]))
            });
            let mut got = ids(&rows);
            got.sort_unstable();
            assert_eq!(got, ["fabric.dhcp.api-path", "fabric.dpf.cluster-vip"]);
            for row in &rows {
                assert_eq!(row.status, Status::Error, "{}", row.id);
                assert!(
                    !row.observed.contains("--scope"),
                    "{}: {}",
                    row.id,
                    row.observed
                );
            }
        });
    }
}
