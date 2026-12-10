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

//! Reads from the cluster with `kubectl` on a site controller, for the DPF checks.
//!
//! A script is a shell function `k` (`kubectl -n dpf-operator-system get ...`, printing the
//! value and then `status=<exit status>`) and one `echo '@@nico-pre:<label>@@'; k ...` line per
//! value. The values are `jsonpath` scalars, so each is the bare text `kubectl` prints.

use super::frr::Sections;
use super::pxe::exit_status;
use crate::probe::{Runner, Target};

/// The namespace of the DPF operator and of what it creates.
pub(super) const NAMESPACE: &str = "dpf-operator-system";

/// What `kubectl` printed for one value: the value, or why it could not be read.
pub(super) type Value = Result<String, String>;

/// The start of every read script: the function `k` the lines after it call.
pub(super) fn prelude() -> String {
    format!(
        "k() {{ out=$(kubectl -n {NAMESPACE} get \"$@\" 2>&1); st=$?; printf '%s\\nstatus=%s\\n' \"$out\" \"$st\"; }}\n"
    )
}

/// The value under `label`: the text before its `status=` line when that is 0, else the first
/// line `kubectl` printed.
pub(super) fn value(sections: &Sections, label: &str) -> Value {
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

/// Runs `script` on `target`. Nothing printed is unreadable, with the first line of stderr and the
/// exit status; the caller decides which value tells a usable controller from one without
/// `kubectl` or a kubeconfig.
pub(super) fn read(runner: &Runner, target: &Target, script: &str) -> Result<Sections, String> {
    let out = runner
        .run(target, &["sh", "-c", script], None)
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
    Ok(sections)
}
