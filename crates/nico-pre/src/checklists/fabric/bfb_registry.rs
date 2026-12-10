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

//! `fabric.dpf.bfb-registry`: with the DPF operator installed, the DPU's BMC and the DPU reach
//! the BFB registry over HTTP.
//!
//! DPF's provisioning controller has the DPU's BMC download the BFB and `bf.cfg` over plain HTTP
//! from the `bfb-registry` Service, and the DPU then installs its `dpu-agent` package from the
//! same address under `/deb/`. With NICo's setup (a Redfish install and no load-balancer address)
//! the address is `http://<host IP of the registry's node>:<NodePort of the Service>`; a
//! `loadBalancerAddress` in the `DPFOperatorConfig` replaces it. Both are read from the cluster
//! with `kubectl` on a site controller, then `GET <address>/deb/Packages`, the file `apt` reads,
//! is asked from the BMC probe host and from the admin probe host. The BFB itself is not
//! fetched: it exists only once Core has created the `BFB` object.

use std::net::IpAddr;

use eyre::eyre;

use super::frr::{Sections, deferred_note};
use super::pxe::{curl_message, curl_reason, exit_status};
use super::vantage::probe_hosts;
use crate::harness::{Ctx, Outcome};
use crate::probe::{self, Runner, Target};
use crate::sitedef::SiteDef;

/// The namespace of the DPF operator and of the `bfb-registry` Pod and Service.
const NAMESPACE: &str = "dpf-operator-system";
/// The file `apt` reads from the repository the registry serves for the `dpu-agent` package.
const PATH: &str = "/deb/Packages";
/// Seconds `curl` waits to connect, and at most for the request.
const CONNECT: &str = "5";
const MAX_TIME: &str = "15";

pub(super) fn run(ctx: &Ctx) -> eyre::Result<Outcome> {
    if !ctx.decided("dpf", "Install") {
        return Ok(Outcome::Skip(
            "`dpf` is not `Install`: no DPU is provisioned through DPF".to_string(),
        ));
    }
    check(ctx.sd, &probe::shared())
}

/// The script a site controller runs: the three values that make the registry's address, each
/// under a `@@nico-pre:` line with the exit status of `kubectl` after it.
fn read_script() -> String {
    format!(
        "k() {{ out=$(kubectl -n {NAMESPACE} get \"$@\" 2>&1); st=$?; printf '%s\\nstatus=%s\\n' \"$out\" \"$st\"; }}\n\
         echo '@@nico-pre:lb@@'; k dpfoperatorconfig -o jsonpath='{{.items[*].spec.provisioningController.registry.loadBalancerAddress}}'\n\
         echo '@@nico-pre:port@@'; k svc bfb-registry -o jsonpath='{{.spec.ports[0].nodePort}}'\n\
         echo '@@nico-pre:host@@'; k pod bfb-registry -o jsonpath='{{.status.hostIP}}'\n"
    )
}

/// What `kubectl` printed for one value: the value, or why it could not be read.
type Value = Result<String, String>;

/// What the cluster says about where the registry is.
#[derive(Debug, Clone, PartialEq)]
struct Cluster {
    /// `registry.loadBalancerAddress` of the `DPFOperatorConfig`; empty when it sets none.
    load_balancer: String,
    /// The NodePort of the `bfb-registry` Service.
    port: Value,
    /// The host IP of the `bfb-registry` Pod's node.
    host: Value,
}

fn value(sections: &Sections, label: &str) -> Value {
    let Some(text) = sections.get(label) else {
        return Err("no output".to_string());
    };
    let body: Vec<&str> = text.lines().filter(|l| !l.starts_with("status=")).collect();
    let body = body.join("\n").trim().to_string();
    match exit_status(text) {
        0 => Ok(body),
        n => Err(body
            .lines()
            .find(|l| !l.trim().is_empty())
            .map_or_else(|| format!("kubectl exit {n}"), str::to_string)),
    }
}

/// Reads the cluster from one site controller. A controller that cannot list the
/// `DPFOperatorConfig` (no `kubectl`, no kubeconfig, no such resource) is unreadable: another one
/// may answer.
fn read_cluster(runner: &Runner, target: &Target) -> Result<Cluster, String> {
    let out = runner
        .run(target, &["sh", "-c", &read_script()], None)
        .map_err(|e| e.to_string())?;
    let sections = Sections::parse(&out.stdout_text());
    if sections.is_empty() {
        return Err(
            match out.stderr_text().lines().find(|l| !l.trim().is_empty()) {
                Some(err) => format!("no output ({err}; exit {})", out.status),
                None => format!("no output (exit {})", out.status),
            },
        );
    }
    let load_balancer = value(&sections, "lb")
        .map_err(|e| format!("cannot list the DPFOperatorConfig with kubectl: {e}"))?;
    Ok(Cluster {
        load_balancer,
        port: value(&sections, "port"),
        host: value(&sections, "host"),
    })
}

/// Characters an address read from the cluster may hold before it reaches a shell command.
fn is_plain_address(text: &str) -> bool {
    text.starts_with("http://")
        && text.len() > "http://".len()
        && text.chars().all(|c| {
            c.is_ascii_alphanumeric() || matches!(c, '.' | ':' | '-' | '_' | '/' | '[' | ']')
        })
}

/// The registry's base address, as the DPF provisioning controller builds it, or why there is
/// none.
fn registry_base(c: &Cluster) -> Result<String, String> {
    if !c.load_balancer.is_empty() {
        return if is_plain_address(&c.load_balancer) {
            Ok(c.load_balancer.trim_end_matches('/').to_string())
        } else {
            Err(format!(
                "registry.loadBalancerAddress `{}` of the DPFOperatorConfig is not a plain http:// address",
                c.load_balancer
            ))
        };
    }
    let port = c
        .port
        .as_ref()
        .map_err(|e| format!("the bfb-registry Service cannot be read: {e}"))?;
    let port: u16 = match port.parse() {
        Ok(p) if p > 0 => p,
        _ => {
            return Err(format!(
                "the bfb-registry Service has no NodePort (`{port}`)"
            ));
        }
    };
    let host = c
        .host
        .as_ref()
        .map_err(|e| format!("the bfb-registry Pod cannot be read: {e}"))?;
    match host.parse::<IpAddr>() {
        Ok(IpAddr::V4(h)) => Ok(format!("http://{h}:{port}")),
        Ok(IpAddr::V6(h)) => Ok(format!("http://[{h}]:{port}")),
        Err(_) => Err(format!(
            "the bfb-registry Pod has no host IP yet (`{host}`): it is not scheduled"
        )),
    }
}

/// The script a probe host runs.
fn probe_script(url: &str) -> String {
    format!(
        "curl -sS -o /dev/null -w 'code=%{{http_code}}\\n' --connect-timeout {CONNECT} --max-time {MAX_TIME} '{url}' 2>&1; echo \"status=$?\"\n"
    )
}

/// What one request said.
#[derive(Debug, Default, Clone, PartialEq)]
struct Reply {
    /// The exit status of `curl`.
    status: i32,
    code: Option<u16>,
    message: Option<String>,
}

fn parse_reply(text: &str) -> Reply {
    Reply {
        status: exit_status(text),
        code: text
            .lines()
            .find_map(|l| l.strip_prefix("code="))
            .and_then(|c| c.trim().parse().ok())
            .filter(|c| *c != 0),
        message: curl_message(text),
    }
}

#[derive(Debug, PartialEq)]
enum Verdict {
    Ok,
    Warn(String),
    Fail(String),
}

fn judge(r: &Reply) -> Verdict {
    match (r.status, r.code) {
        (0, Some(200)) => Verdict::Ok,
        (0, Some(code)) => Verdict::Warn(format!(
            "answers {code}, not 200: another service may hold the address"
        )),
        (0, None) => Verdict::Fail("no HTTP status in the answer".to_string()),
        (n, _) => Verdict::Fail(match &r.message {
            // curl's own words, without the `(7) ` of its exit status.
            Some(m) => format!(
                "{}: {}",
                curl_reason(n),
                m.split_once(") ").map_or(m.as_str(), |(_, words)| words)
            ),
            None => curl_reason(n),
        }),
    }
}

fn check(sd: &SiteDef, runner: &Runner) -> eyre::Result<Outcome> {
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
    let mut unread = Vec::new();
    let mut found = None;
    for sc in controllers {
        match read_cluster(runner, &Target::Ssh(sc.host_name.clone())) {
            Ok(c) => {
                found = Some((sc.host_name.as_str(), c));
                break;
            }
            Err(e) => unread.push(format!("{}: {e}", sc.host_name)),
        }
    }
    let Some((from, cluster)) = found else {
        return Err(eyre!(
            "could not read the DPF registry's address from {}",
            unread.join("; ")
        ));
    };
    let base = match registry_base(&cluster) {
        Ok(b) => b,
        Err(why) => {
            return Ok(Outcome::Fail {
                observed: format!("{from}: {why}"),
                fix: "the DPF provisioning controller creates the registry when it starts: \
                      check its pods in dpf-operator-system, or set a valid \
                      registry.loadBalancerAddress"
                    .to_string(),
            });
        }
    };
    let url = format!("{base}{PATH}");
    let script = probe_script(&url);
    let mut fails = Vec::new();
    let mut warns = Vec::new();
    let mut unreached = Vec::new();
    let mut ok = 0;
    for v in &vantages {
        let out = match runner.run(&v.target, &["sh", "-c", &script], None) {
            Ok(out) => out,
            Err(e) => {
                unreached.push(format!("{}: {e}", v.name));
                continue;
            }
        };
        let reply = parse_reply(&out.stdout_text());
        if out.status == 127 || reply.status == 127 {
            unreached.push(format!("{}: `curl` is not installed there", v.name));
            continue;
        }
        match judge(&reply) {
            Verdict::Ok => ok += 1,
            Verdict::Warn(why) => warns.push(format!("{}: {why} ({url})", v.name)),
            Verdict::Fail(why) => fails.push(format!("{}: {why} ({url})", v.name)),
        }
    }
    let note = deferred_note(
        &deferred
            .iter()
            .map(|d| d.to_string())
            .collect::<Vec<String>>(),
    );
    if !fails.is_empty() {
        return Ok(Outcome::Fail {
            observed: format!("{}{note}", fails.join("; ")),
            fix: "the route from that segment to the controller node that holds the registry \
                  (or to the load balancer), or a firewall closing the NodePort range \
                  (30000-32767 by default)"
                .to_string(),
        });
    }
    if !unreached.is_empty() {
        return Err(eyre!("could not fetch from {}", unreached.join("; ")));
    }
    if !warns.is_empty() {
        return Ok(Outcome::Warn {
            observed: format!("{}{note}", warns.join("; ")),
            fix: "confirm the address is the bfb-registry's, not another service's".to_string(),
        });
    }
    Ok(Outcome::Pass(format!(
        "{ok} vantage points fetch {url} (200); address read from {from}{note}"
    )))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::checklists::fabric::frr::fixture_section;
    use crate::fixture::Example;

    /// What curl 8.14 printed for the request this check makes (captured in containers against a
    /// local HTTP server): a 200, a 404, a refused connection, a timeout and a name that does not
    /// resolve, each followed by the exit status.
    const REAL: &str = include_str!("fixtures/curl-bfb-registry-linux.txt");

    fn real(heading: &str) -> String {
        fixture_section(REAL, heading)
    }

    /// Real `curl` output read: the code and the exit status, and curl's own message when it
    /// failed; a request that got no answer has code 000, which is no status.
    #[test]
    fn real_curl_output_is_read() {
        let ok = parse_reply(&real("ok"));
        assert_eq!((ok.status, ok.code, ok.message), (0, Some(200), None));
        assert_eq!(parse_reply(&real("404")).code, Some(404));
        let refused = parse_reply(&real("refused"));
        assert_eq!((refused.status, refused.code), (7, None));
        assert!(
            refused
                .message
                .as_deref()
                .is_some_and(|m| m.contains("Failed to connect")),
            "{refused:?}"
        );
        assert_eq!(parse_reply(&real("timeout")).status, 28);
        assert_eq!(parse_reply(&real("no name")).status, 6);
    }

    /// Each way a request can end, as the check judges it.
    #[test]
    fn a_request_passes_warns_or_fails_by_how_it_ends() {
        assert_eq!(judge(&parse_reply(&real("ok"))), Verdict::Ok);
        assert!(matches!(
            judge(&parse_reply(&real("404"))),
            Verdict::Warn(w) if w.contains("answers 404, not 200")
        ));
        for (heading, want) in [
            ("refused", "connection refused or the host is unreachable"),
            ("timeout", "timed out"),
            ("no name", "the name did not resolve"),
        ] {
            let Verdict::Fail(why) = judge(&parse_reply(&real(heading))) else {
                panic!("{heading}")
            };
            assert!(why.starts_with(want), "{heading}: {why}");
        }
        assert!(matches!(
            judge(&Reply {
                status: 0,
                code: None,
                message: None
            }),
            Verdict::Fail(w) if w.contains("no HTTP status")
        ));
    }

    /// `kubectl`'s output for the three reads, as `jsonpath` prints a bare value (written by
    /// hand: no DPF cluster was available to capture it).
    fn cluster(lb: &str, port: &str, host: &str) -> String {
        format!(
            "@@nico-pre:lb@@\n{lb}\nstatus=0\n@@nico-pre:port@@\n{port}\nstatus=0\n@@nico-pre:host@@\n{host}\nstatus=0\n"
        )
    }

    /// The address is the load balancer's when the config sets one, else the Pod's host IP and
    /// the Service's NodePort; what is missing or not an address says what.
    #[test]
    fn the_address_comes_from_the_cluster() {
        let c = |lb: &str, port: Value, host: Value| Cluster {
            load_balancer: lb.to_string(),
            port,
            host,
        };
        let ok = |s: &str| Ok(s.to_string());
        let err = |s: &str| Err(s.to_string());
        let cases = [
            (
                "node address and NodePort",
                c("", ok("30755"), ok("10.10.60.11")),
                Ok("http://10.10.60.11:30755"),
            ),
            (
                "an IPv6 node",
                c("", ok("30755"), ok("fd00:60::11")),
                Ok("http://[fd00:60::11]:30755"),
            ),
            (
                "a load balancer replaces both",
                c(
                    "http://10.10.126.230:8082/",
                    err("not found"),
                    err("not found"),
                ),
                Ok("http://10.10.126.230:8082"),
            ),
            (
                "no Service",
                c(
                    "",
                    err("services \"bfb-registry\" not found"),
                    ok("10.10.60.11"),
                ),
                Err("the bfb-registry Service cannot be read: services \"bfb-registry\" not found"),
            ),
            (
                "no NodePort",
                c("", ok(""), ok("10.10.60.11")),
                Err("the bfb-registry Service has no NodePort (``)"),
            ),
            (
                "a NodePort of 0 is none",
                c("", ok("0"), ok("10.10.60.11")),
                Err("the bfb-registry Service has no NodePort (`0`)"),
            ),
            (
                "no Pod",
                c("", ok("30755"), err("pods \"bfb-registry\" not found")),
                Err("the bfb-registry Pod cannot be read: pods \"bfb-registry\" not found"),
            ),
            (
                "a Pod not scheduled",
                c("", ok("30755"), ok("")),
                Err("the bfb-registry Pod has no host IP yet (``): it is not scheduled"),
            ),
            (
                "shell syntax in the load balancer",
                c("http://x';reboot;'", ok("1"), ok("10.0.0.1")),
                Err(
                    "registry.loadBalancerAddress `http://x';reboot;'` of the DPFOperatorConfig is not a plain http:// address",
                ),
            ),
            (
                "a load balancer that is not http",
                c("10.10.126.230:8082", ok("1"), ok("10.0.0.1")),
                Err(
                    "registry.loadBalancerAddress `10.10.126.230:8082` of the DPFOperatorConfig is not a plain http:// address",
                ),
            ),
        ];
        for (name, cluster, want) in cases {
            assert_eq!(
                registry_base(&cluster),
                want.map(str::to_string).map_err(str::to_string),
                "{name}"
            );
        }
    }

    /// The scripts hold only the constants and an address the check validated.
    #[test]
    fn the_scripts_are_what_the_check_means() {
        let s = read_script();
        for want in [
            "kubectl -n dpf-operator-system get",
            "k dpfoperatorconfig -o jsonpath='{.items[*].spec.provisioningController.registry.loadBalancerAddress}'",
            "k svc bfb-registry -o jsonpath='{.spec.ports[0].nodePort}'",
            "k pod bfb-registry -o jsonpath='{.status.hostIP}'",
        ] {
            assert!(s.contains(want), "{want}: {s}");
        }
        let p = probe_script("http://10.10.60.11:30755/deb/Packages");
        assert!(
            p.contains("--connect-timeout 5 --max-time 15 'http://10.10.60.11:30755/deb/Packages'"),
            "{p}"
        );
    }

    /// The read script run here with a stand-in `kubectl`: the three reads are made, in the
    /// DPF namespace, and a failing one carries its status.
    #[test]
    fn the_read_script_runs_three_kubectl_reads() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("args");
        probe::write_script(
            &dir.path().join("kubectl"),
            &format!(
                "echo \"ARGS: $*\" >> {}\ncase \"$*\" in\n  *dpfoperatorconfig*) printf '' ;;\n  *svc*) printf 30755 ;;\n  *pod*) echo 'Error from server (NotFound): pods \"bfb-registry\" not found'; exit 1 ;;\nesac",
                log.display()
            ),
        );
        let out = std::process::Command::new("sh")
            .arg("-c")
            .arg(read_script())
            .env("PATH", format!("{}:/usr/bin:/bin", dir.path().display()))
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&out.stdout);
        let sections = Sections::parse(&text);
        assert_eq!(value(&sections, "lb"), Ok(String::new()));
        assert_eq!(value(&sections, "port"), Ok("30755".to_string()));
        assert_eq!(
            value(&sections, "host"),
            Err("Error from server (NotFound): pods \"bfb-registry\" not found".to_string())
        );
        let args = std::fs::read_to_string(&log).unwrap();
        assert!(
            args.contains("ARGS: -n dpf-operator-system get svc bfb-registry -o jsonpath={.spec.ports[0].nodePort}"),
            "{args}"
        );
    }

    /// A stand-in `ssh`: a controller read prints `kubectl_out`, any other command is a probe
    /// and prints `probe_out`, as `curl` and `kubectl` printed them. `sc1_out`, when given, is
    /// what the read on `sc1` prints instead.
    fn site(
        dir: &std::path::Path,
        sc1_out: Option<&str>,
        kubectl_out: &str,
        probe_out: &str,
    ) -> Runner {
        let path = dir.join("ssh");
        let sc1 = sc1_out.map_or(String::new(), |o| {
            format!("  *sc1*kubectl*) cat <<'NICO_EOF'\n{o}\nNICO_EOF\n;;\n")
        });
        probe::write_script(
            &path,
            &format!(
                "case \"$*\" in\n{sc1}  *kubectl*) cat <<'NICO_EOF'\n{kubectl_out}\nNICO_EOF\n;;\n  *) cat <<'NICO_EOF'\n{probe_out}\nNICO_EOF\n;;\nesac\nprintf '\\n@nico-pre-exit=0@\\n' >&2"
            ),
        );
        Runner::default().with_ssh_program(path)
    }

    /// The whole check over the example: both probe hosts fetch the address the cluster gives;
    /// a refused connection fails naming the vantage point and the address; another status
    /// warns; a registry that is not deployed fails; a controller that cannot run `kubectl`
    /// is passed over for the next one, and none that can is an error.
    #[test]
    fn the_check_fetches_from_each_vantage_point() {
        let example = Example::new();
        example.with_ctx(|ctx| {
            let dir = tempfile::tempdir().unwrap();
            let k = cluster("", "30755", "10.10.60.11");
            let url = "http://10.10.60.11:30755/deb/Packages";

            let outcome = check(ctx.sd, &site(dir.path(), None, &k, &real("ok"))).unwrap();
            assert_eq!(
                outcome,
                Outcome::Pass(format!(
                    "2 vantage points fetch {url} (200); address read from sc1"
                ))
            );

            let outcome = check(ctx.sd, &site(dir.path(), None, &k, &real("refused"))).unwrap();
            let Outcome::Fail { observed, fix } = &outcome else {
                panic!("{outcome:?}")
            };
            assert!(
                observed.starts_with(
                    "probeHosts.admin 10.10.60.250: connection refused or the host is unreachable: Failed to connect"
                ) && observed.contains(&format!("({url}); hosts.bmcProbeHost 10.10.250.20: connection refused")),
                "{observed}"
            );
            assert!(fix.contains("NodePort range"), "{fix}");

            let outcome = check(ctx.sd, &site(dir.path(), None, &k, &real("404"))).unwrap();
            let Outcome::Warn { observed, .. } = &outcome else {
                panic!("{outcome:?}")
            };
            assert!(
                observed.contains("probeHosts.admin 10.10.60.250: answers 404, not 200"),
                "{observed}"
            );

            // No Service: the registry is not deployed.
            let none = "@@nico-pre:lb@@\n\nstatus=0\n@@nico-pre:port@@\nError from server (NotFound): services \"bfb-registry\" not found\nstatus=1\n@@nico-pre:host@@\n10.10.60.11\nstatus=0\n";
            let outcome = check(ctx.sd, &site(dir.path(), None, none, &real("ok"))).unwrap();
            let Outcome::Fail { observed, .. } = &outcome else {
                panic!("{outcome:?}")
            };
            assert!(
                observed.starts_with("sc1: the bfb-registry Service cannot be read: Error from server (NotFound)"),
                "{observed}"
            );

            // `sc1` has no `kubectl`: `sc2` is asked, and named as the source.
            let missing = "@@nico-pre:lb@@\nsh: 1: kubectl: not found\nstatus=127\n";
            let outcome = check(ctx.sd, &site(dir.path(), Some(missing), &k, &real("ok"))).unwrap();
            let Outcome::Pass(text) = &outcome else {
                panic!("{outcome:?}")
            };
            assert!(text.ends_with("address read from sc2"), "{text}");

            // No controller can: an error, not a pass.
            let err = check(ctx.sd, &site(dir.path(), None, missing, &real("ok")))
                .unwrap_err()
                .to_string();
            assert!(
                err.contains("sc1: cannot list the DPFOperatorConfig with kubectl: sh: 1: kubectl: not found")
                    && err.contains("sc3:"),
                "{err}"
            );
        });
    }

    /// The whole of `run` over a stand-in `ssh`; without `dpf` `Install` the check skips, and with
    /// no probe host stated it skips naming what is missing; a probe host without `curl` is an
    /// error.
    #[test]
    fn skips_and_a_probe_host_without_curl() {
        let example = Example::new();
        example.with_ctx(|ctx| {
            let dir = tempfile::tempdir().unwrap();
            let k = cluster("", "30755", "10.10.60.11");
            let outcome = probe::with_test_runner(site(dir.path(), None, &k, &real("ok")), || {
                run(ctx).unwrap()
            });
            assert!(matches!(outcome, Outcome::Pass(_)), "{outcome:?}");
            let err = check(
                ctx.sd,
                &site(dir.path(), None, &k, "sh: 1: curl: not found\nstatus=127"),
            )
            .unwrap_err()
            .to_string();
            assert!(err.contains("`curl` is not installed there"), "{err}");
        });
        // `dpf` pinned to Skip: no DPU is provisioned through DPF.
        let example = Example::new();
        example.splice("site-def.yaml", "  # dpf: Install", "  dpf: Skip");
        let outcome = example.run(run);
        assert!(
            matches!(&outcome, Outcome::Skip(w) if w.contains("`dpf` is not `Install`")),
            "{outcome:?}"
        );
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
