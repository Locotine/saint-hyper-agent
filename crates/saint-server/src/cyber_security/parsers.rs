//! Turns each scanner's report (JSON or SARIF) into findings (TypeScript
//! `cyberSecurity/scanners/parsers.ts`). A malformed entry is skipped, and a secret's value is
//! never kept.

use std::collections::{HashMap, HashSet};

use serde_json::Value;

use super::findings::{clip, or_none, text, Finding, Severity};

/// A scanner can report thousands of dependency alerts; the board keeps the worst of them.
pub(super) const FINDING_CAP: usize = 100;

fn from_score(score: f64) -> Severity {
    match score {
        score if score >= 9.0 => Severity::Critical,
        score if score >= 7.0 => Severity::High,
        score if score >= 4.0 => Severity::Medium,
        _ => Severity::Low,
    }
}

fn from_name(value: &Value) -> Option<Severity> {
    Some(match value.as_str()?.trim().to_ascii_lowercase().as_str() {
        "critical" => Severity::Critical,
        "high" | "error" => Severity::High,
        "medium" | "moderate" | "warning" => Severity::Medium,
        "low" | "info" | "note" | "style" | "none" => Severity::Low,
        _ => return None,
    })
}

fn score(value: &Value) -> Option<Severity> {
    let score: f64 = value.as_str()?.trim().parse().ok()?;
    score.is_finite().then(|| from_score(score))
}

fn items(value: &Value) -> &[Value] {
    value.as_array().map_or(&[], Vec::as_slice)
}

fn line(value: &Value) -> Option<i64> {
    value.as_i64().filter(|line| *line >= 0)
}

pub(crate) fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        let code = (bytes[index] == b'%')
            .then(|| text.get(index + 1..index + 3))
            .flatten()
            .and_then(|hex| u8::from_str_radix(hex, 16).ok());
        out.push(code.unwrap_or(bytes[index]));
        index += if code.is_some() { 3 } else { 1 };
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// A path relative to the scanned folder, so findings read the same on every host. A path
/// outside the folder stays as the scanner wrote it, and Windows separators become `/`.
fn relative_path(root: &str, file: &Value, windows: bool) -> Option<String> {
    let mut path = or_none(text(file, 500))?;
    if path
        .get(..5)
        .is_some_and(|p| p.eq_ignore_ascii_case("file:"))
    {
        path = percent_decode(path[5..].strip_prefix("//").unwrap_or(&path[5..]));
        if windows {
            path = path.strip_prefix('/').unwrap_or(&path).to_string();
        }
    }
    let shown = |path: &str| {
        if windows {
            path.replace('\\', "/")
        } else {
            path.to_string()
        }
    };
    let (full, base) = (shown(&path), shown(root));
    let base = base.trim_end_matches('/');
    let same = |a: &str, b: &str| a == b || (windows && a.eq_ignore_ascii_case(b));
    let inside = full
        .get(..base.len())
        .filter(|start| same(start, base))
        .and_then(|_| full[base.len()..].strip_prefix('/'))
        .filter(|rest| !rest.split('/').any(|part| part == ".."));
    or_none(inside.unwrap_or(&full).to_string())
}

fn relative(root: &str, file: &Value) -> Option<String> {
    relative_path(root, file, cfg!(windows))
}

/// Worst first, then capped; also says how many were left out.
pub(super) fn keep_worst(mut findings: Vec<Finding>) -> (Vec<Finding>, usize) {
    findings.sort_by_key(|finding| std::cmp::Reverse(finding.severity));
    let dropped = findings.len().saturating_sub(FINDING_CAP);
    findings.truncate(FINDING_CAP);
    (findings, dropped)
}

/// `None` when the report is not the JSON the scanner promises, which must not read as clean.
fn json(report: &str) -> Option<Value> {
    serde_json::from_str(report).ok()
}

/// The matched value is never read, so no secret reaches the database.
pub(super) fn gitleaks(report: &str, root: &str) -> Option<Vec<Finding>> {
    let report = json(report)?;
    let findings = items(&report).iter().filter(|item| item.is_object());
    Some(
        findings
            .map(|item| {
                let rule = or_none(text(&item["RuleID"], 80)).unwrap_or_else(|| "secret".into());
                Finding {
                    title: clip(&format!("Secret in source: {rule}"), 200),
                    severity: Severity::High,
                    category: "secrets".into(),
                    file: relative(root, &item["File"]),
                    line: line(&item["StartLine"]),
                    detail: or_none(text(&item["Description"], 500)).unwrap_or_else(|| {
                        "A credential-like value is committed to the repository.".into()
                    }),
                    fix: "Remove it from the code and the git history, rotate the credential, and load it from the environment or a secret store.".into(),
                }
            })
            .collect(),
    )
}

/// One finding per vulnerable package and advisory.
pub(super) fn osv(report: &str, root: &str) -> Option<Vec<Finding>> {
    let report = json(report)?;
    let mut seen = HashSet::new();
    let mut findings = Vec::new();
    for result in items(&report["results"]) {
        let file = relative(root, &result["source"]["path"]);
        for entry in items(&result["packages"]) {
            let name = text(&entry["package"]["name"], 120);
            let version = text(&entry["package"]["version"], 60);
            for advisory in items(&entry["vulnerabilities"]) {
                let id = text(&advisory["id"], 80);
                if id.is_empty()
                    || name.is_empty()
                    || !seen.insert((id.clone(), name.clone(), version.clone(), file.clone()))
                {
                    continue;
                }
                let group = items(&entry["groups"])
                    .iter()
                    .find(|group| items(&group["ids"]).iter().any(|other| *other == id));
                let severity = from_name(&advisory["database_specific"]["severity"])
                    .or_else(|| score(&group?["max_severity"]))
                    .unwrap_or(Severity::Medium);
                let fixed = items(&advisory["affected"])
                    .iter()
                    .flat_map(|affected| items(&affected["ranges"]))
                    .flat_map(|range| items(&range["events"]))
                    .find_map(|event| or_none(text(&event["fixed"], 60)));
                let at = or_none(version.clone()).map_or(String::new(), |v| format!("@{v}"));
                findings.push(Finding {
                    title: clip(&format!("{id}: {name}{at}"), 200),
                    severity,
                    category: "supply-chain".into(),
                    file: file.clone(),
                    line: None,
                    detail: or_none(text(&advisory["summary"], 300))
                        .unwrap_or_else(|| text(&advisory["details"], 500)),
                    fix: match fixed {
                        Some(fixed) => format!("Upgrade {name} to {fixed} or later."),
                        None => format!("Upgrade or replace {name}."),
                    },
                });
            }
        }
    }
    Some(findings)
}

pub(super) fn hadolint(report: &str, root: &str) -> Option<Vec<Finding>> {
    let report = json(report)?;
    let findings = items(&report).iter().filter_map(|item| {
        let code = or_none(text(&item["code"], 20))?;
        Some(Finding {
            title: format!("{code}: {}", text(&item["message"], 160)),
            severity: from_name(&item["level"]).unwrap_or(Severity::Low),
            category: "container".into(),
            file: relative(root, &item["file"]),
            line: line(&item["line"]),
            detail: text(&item["message"], 500),
            fix: format!("Follow the hadolint rule {code}."),
        })
    });
    Some(findings.collect())
}

/// What a SARIF rule id says about the area, for scanners that mix several kinds of finding.
fn category_of_rule(rule: &str, file: Option<&str>) -> &'static str {
    let rule = rule.to_ascii_uppercase();
    let file = file.unwrap_or_default().to_lowercase();
    let starts = |prefixes: &[&str]| prefixes.iter().any(|prefix| rule.starts_with(prefix));
    let docker_rule = rule
        .strip_prefix("AVD-")
        .unwrap_or(&rule)
        .strip_prefix("DS")
        .map(|rest| rest.strip_prefix('-').unwrap_or(rest))
        .is_some_and(|rest| rest.starts_with(|c: char| c.is_ascii_digit()));
    if starts(&["CVE-", "GHSA-", "OSV-", "PYSEC-", "RUSTSEC-"]) {
        "supply-chain"
    } else if file.contains("dockerfile") || docker_rule {
        "container"
    } else if file.ends_with(".tf")
        || file.ends_with(".tfvars")
        || file.contains("cloudformation")
        || file.contains("terraform")
        || starts(&["AVD-AWS", "AVD-AZU", "AVD-GCP"])
    {
        "cloud"
    } else if starts(&["AVD-KSV"]) {
        "container"
    } else {
        "misconfiguration"
    }
}

/// SARIF 2.1, as trivy writes it.
pub(super) fn sarif(report: &str, root: &str) -> Option<Vec<Finding>> {
    let report = json(report)?;
    let mut findings = Vec::new();
    for run in items(&report["runs"]) {
        let rules: HashMap<String, &Value> = items(&run["tool"]["driver"]["rules"])
            .iter()
            .map(|rule| (text(&rule["id"], 120), rule))
            .collect();
        for result in items(&run["results"]) {
            let rule_id = text(&result["ruleId"], 120);
            let rule = rules.get(&rule_id).copied().unwrap_or(&Value::Null);
            let severity = score(&rule["properties"]["security-severity"])
                .or_else(|| from_name(&rule["defaultConfiguration"]["level"]))
                .or_else(|| from_name(&result["level"]))
                .unwrap_or(Severity::Medium);
            let place = &result["locations"][0]["physicalLocation"];
            let file = relative(root, &place["artifactLocation"]["uri"]);
            let message = text(&result["message"]["text"], 600);
            let title = or_none(text(&rule["shortDescription"]["text"], 160))
                .or_else(|| or_none(clip(message.lines().next().unwrap_or_default(), 160)))
                .unwrap_or_else(|| rule_id.clone());
            if title.is_empty() {
                continue;
            }
            findings.push(Finding {
                title: if title.starts_with(&rule_id) {
                    title
                } else {
                    clip(&format!("{rule_id}: {title}"), 200)
                },
                severity,
                category: category_of_rule(&rule_id, file.as_deref()).into(),
                file,
                line: line(&place["region"]["startLine"]),
                detail: message,
                fix: or_none(text(&rule["help"]["text"], 500))
                    .unwrap_or_else(|| "See the rule's guidance.".into()),
            });
        }
    }
    Some(findings)
}

fn category_of_tags(tags: &[String]) -> &'static str {
    let has = |names: &[&str]| tags.iter().any(|tag| names.contains(&tag.as_str()));
    if has(&["cve"]) {
        "supply-chain"
    } else if has(&["exposure", "tech", "panel"]) {
        "info-exposure"
    } else if has(&["misconfig", "config"]) {
        "misconfiguration"
    } else {
        "web"
    }
}

/// nuclei's report, one JSON object per line. Only the template's own words are kept: the
/// request, the response and extracted values are dropped, so a leaked secret or a page body
/// never reaches the database, and the matched URL is reduced to its path.
pub(super) fn nuclei(report: &str) -> Option<Vec<Finding>> {
    let mut seen = HashSet::new();
    let findings = report.lines().filter_map(json).filter_map(|item| {
        let info = &item["info"];
        let template = or_none(text(&item["template-id"], 120))?;
        let name = or_none(text(&info["name"], 160))?;
        let path = reqwest::Url::parse(&text(&item["matched-at"], 500))
            .ok()
            .map(|url| {
                let query = if url.query().is_some_and(|q| !q.is_empty()) {
                    "?…"
                } else {
                    ""
                };
                clip(&format!("{}{query}", url.path()), 200)
            });
        if !seen.insert((template.clone(), path.clone())) {
            return None;
        }
        let tags: Vec<String> = items(&info["tags"])
            .iter()
            .filter_map(|tag| Some(tag.as_str()?.to_lowercase()))
            .collect();
        let at = path.as_ref().map_or(String::new(), |p| format!(" at {p}"));
        let matcher = or_none(text(&item["matcher-name"], 80))
            .map_or(String::new(), |matcher| format!(" ({matcher})"));
        let description = or_none(text(&info["description"], 400))
            .map_or(String::new(), |description| format!("{description} "));
        Some(Finding {
            title: clip(&format!("{template}: {name}"), 200),
            severity: from_name(&info["severity"]).unwrap_or(Severity::Low),
            category: category_of_tags(&tags).into(),
            detail: format!("{description}Seen on the running app{at}{matcher}."),
            file: path,
            line: None,
            fix: or_none(text(&info["remediation"], 500)).unwrap_or_else(|| {
                "Remove or restrict what the template found, then run the scan again.".into()
            }),
        })
    });
    Some(findings.collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const ROOT: &str = "/work/app";

    fn codes(findings: &[Finding]) -> Vec<&str> {
        let mut codes: Vec<&str> = findings
            .iter()
            .map(|finding| finding.title.split(':').next().unwrap())
            .collect();
        codes.sort_unstable();
        codes
    }

    // Reports captured from the real scanners at the pinned versions, scanning a deliberately
    // vulnerable demo project, with the machine's paths replaced by /work/app.

    #[test]
    fn real_gitleaks_report_keeps_no_secret() {
        let findings = gitleaks(include_str!("fixtures/gitleaks.json"), ROOT).unwrap();
        let mut found: Vec<_> = findings
            .iter()
            .map(|f| (f.title.as_str(), f.file.as_deref(), f.line))
            .collect();
        found.sort_unstable();
        let leak = Some("src/leak.js");
        assert_eq!(
            found,
            [
                ("Secret in source: aws-access-token", leak, Some(2)),
                ("Secret in source: generic-api-key", leak, Some(3)),
                ("Secret in source: github-pat", leak, Some(4)),
            ]
        );
        assert!(!format!("{findings:?}").contains("AKIA"));
    }

    #[test]
    fn real_hadolint_osv_and_trivy_reports() {
        let findings = hadolint(include_str!("fixtures/hadolint.json"), ROOT).unwrap();
        assert_eq!(codes(&findings), ["DL3007", "DL3008", "DL3009", "DL3015"]);
        assert!(findings
            .iter()
            .all(|f| f.file.as_deref() == Some("Dockerfile")));

        let findings = osv(include_str!("fixtures/osv-scanner.json"), ROOT).unwrap();
        assert_eq!(findings.len(), 8);
        assert!(findings
            .iter()
            .all(|f| f.file.as_deref() == Some("package-lock.json")));
        assert!(findings.iter().any(|f| f.severity == Severity::Critical));

        let findings = sarif(include_str!("fixtures/trivy-misconfig.sarif"), ROOT).unwrap();
        assert_eq!(
            codes(&findings),
            ["DS-0001", "DS-0002", "DS-0026", "DS-0029"]
        );
        assert!(findings.iter().all(|f| f.category == "container"));
    }

    #[test]
    fn real_nuclei_report_keeps_no_response() {
        let findings = nuclei(include_str!("fixtures/nuclei.jsonl")).unwrap();
        assert_eq!(
            codes(&findings),
            [
                "codeigniter-env",
                "http-missing-security-headers",
                "laravel-env",
                "tech-detect",
            ]
        );
        assert!(!format!("{findings:?}").contains("hunter2"));
    }

    #[test]
    fn osv_falls_back_to_the_group_score_and_names_the_fix() {
        let report = json!({ "results": [{
            "source": { "path": "/work/app/package.json" },
            "packages": [{
                "package": { "name": "lodash", "version": "4.17.4" },
                "vulnerabilities": [{
                    "id": "GHSA-1",
                    "affected": [{ "ranges": [{ "events": [{ "introduced": "0" }, { "fixed": "4.17.21" }] }] }],
                }],
                "groups": [{ "ids": ["GHSA-1"], "max_severity": "7.4" }],
            }],
        }] });
        let findings = osv(&report.to_string(), ROOT).unwrap();
        assert_eq!(findings[0].title, "GHSA-1: lodash@4.17.4");
        assert_eq!(findings[0].severity, Severity::High);
        assert_eq!(findings[0].fix, "Upgrade lodash to 4.17.21 or later.");
    }

    #[test]
    fn nuclei_merges_repeats_and_maps_tags() {
        let line = |id: &str, severity: &str, tag: &str| {
            json!({
                "template-id": id,
                "info": { "name": "N", "severity": severity, "tags": [tag] },
                "matched-at": "http://127.0.0.1:3000/.env?a=1",
                "matcher-name": "env",
            })
            .to_string()
        };
        let report = [
            "not json".into(),
            "{}".into(),
            line("a", "high", "exposure"),
            line("a", "high", "exposure"),
            line("b", "critical", "cve"),
            line("c", "unknown", "misconfig"),
        ]
        .join("\n");
        let found = nuclei(&report).unwrap();
        let areas: Vec<_> = found
            .iter()
            .map(|f| (f.severity.as_str(), f.category.as_str()))
            .collect();
        assert_eq!(
            areas,
            [
                ("high", "info-exposure"),
                ("critical", "supply-chain"),
                ("low", "misconfiguration"),
            ]
        );
        assert_eq!(found[0].detail, "Seen on the running app at /.env?… (env).");
    }

    #[test]
    fn a_report_that_is_not_json_is_not_a_clean_result() {
        assert!(gitleaks("not json", ROOT).is_none());
        assert_eq!(gitleaks("[]", ROOT), Some(vec![]));
    }

    #[test]
    fn keeps_the_worst_up_to_the_cap() {
        let finding = |severity| Finding {
            title: "f".into(),
            severity,
            category: "x".into(),
            file: None,
            line: None,
            detail: String::new(),
            fix: String::new(),
        };
        let mut many = vec![finding(Severity::Low); FINDING_CAP + 4];
        many.push(finding(Severity::Critical));
        let (kept, dropped) = keep_worst(many);
        assert_eq!((kept.len(), dropped), (FINDING_CAP, 5));
        assert_eq!(kept[0].severity, Severity::Critical);
    }

    #[test]
    fn shows_paths_the_same_on_every_platform() {
        for (windows, root, file, expected) in [
            (false, "/proj", "/proj/src/a.js", "src/a.js"),
            (false, "/proj", "file:///proj/Docker%20file", "Docker file"),
            (false, "/proj", "/etc/passwd", "/etc/passwd"),
            (false, "/proj", "/project/a", "/project/a"),
            (false, "/proj", "src/a.js", "src/a.js"),
            (false, "/proj", "/proj/..hidden", "..hidden"),
            (true, "C:\\Proj", "c:\\proj\\src\\a.js", "src/a.js"),
            (true, "C:\\proj", "C:/proj/src/a.js", "src/a.js"),
            (true, "C:\\proj", "file:///C:/proj/Dockerfile", "Dockerfile"),
            (true, "C:\\proj", "D:\\other\\a.js", "D:/other/a.js"),
            (true, "C:\\proj", "..\\a.js", "../a.js"),
        ] {
            assert_eq!(
                relative_path(root, &json!(file), windows).as_deref(),
                Some(expected),
                "{file}"
            );
        }
    }
}
