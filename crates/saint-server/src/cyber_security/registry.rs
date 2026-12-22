//! The scanners an assessment can run (TypeScript `cyberSecurity/scanners/registry.ts`): what each
//! covers, how to call it, and how to read its report. Each is a separate program, so none of
//! them goes through a model prompt.

use std::path::{Path, PathBuf};

use super::{findings::Finding, inventory::Inventory, parsers};

/// The running app a dynamic scanner may attack: always one loopback port of this machine.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct LocalTarget {
    pub port: u16,
    /// Where the host side connects: the loopback family the app listens on.
    pub ipv6: bool,
}

impl LocalTarget {
    /// What a scanner is given: always a numeric loopback address, never a name.
    pub fn url(&self) -> String {
        format!("http://{}", self.address())
    }

    /// The same port as a bridge opens it inside a sandbox.
    pub fn bridged(&self) -> Self {
        Self {
            port: self.port,
            ipv6: false,
        }
    }

    pub fn address(&self) -> std::net::SocketAddr {
        if self.ipv6 {
            (std::net::Ipv6Addr::LOCALHOST, self.port).into()
        } else {
            (std::net::Ipv4Addr::LOCALHOST, self.port).into()
        }
    }
}

pub(super) struct Context<'a> {
    pub root: &'a Path,
    /// Where the scanner may write its report.
    pub scratch: &'a Path,
    pub inventory: &'a Inventory,
    /// Dynamic scanners only: the app and the templates folder.
    pub dynamic: Option<(&'a LocalTarget, &'a Path)>,
}

pub(super) struct Invocation {
    pub args: Vec<String>,
    /// Set when the scanner writes its report to a file instead of stdout.
    pub output_file: Option<PathBuf>,
}

pub(super) struct Scanner {
    /// Also the executable's name.
    pub id: &'static str,
    pub label: &'static str,
    /// Inventory surfaces that make it worth running; none means every project.
    surfaces: &'static [&'static str],
    /// The only hosts it may reach; a scanner that names none has no network.
    pub egress: &'static [&'static str],
    /// Attacks the running app instead of reading files.
    pub dynamic: bool,
    /// Exit codes besides 0 that mean "nothing to report" when it writes no report.
    pub empty_exit_codes: &'static [i32],
    /// `None` when this project has nothing for it to scan.
    pub invocation: fn(&Context) -> Option<Invocation>,
    /// `None` when the report cannot be read.
    pub parse: fn(&str, &str) -> Option<Vec<Finding>>,
}

fn args(list: &[&str]) -> Vec<String> {
    list.iter().map(|arg| (*arg).to_string()).collect()
}

fn shown(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

pub(super) static SCANNERS: [Scanner; 5] = [
    Scanner {
        id: "gitleaks",
        label: "gitleaks · secrets",
        surfaces: &[],
        egress: &[],
        dynamic: false,
        empty_exit_codes: &[],
        invocation: |context| {
            let report = context.scratch.join("gitleaks.json");
            Some(Invocation {
                args: args(&[
                    "detect",
                    "--source",
                    &shown(context.root),
                    "--no-git",
                    "--no-banner",
                    "--redact",
                    "--exit-code",
                    "0",
                    "--report-format",
                    "json",
                    "--report-path",
                    &shown(&report),
                ]),
                output_file: Some(report),
            })
        },
        parse: parsers::gitleaks,
    },
    Scanner {
        id: "hadolint",
        label: "hadolint · Dockerfile",
        surfaces: &["container"],
        egress: &[],
        dynamic: false,
        empty_exit_codes: &[],
        invocation: |context| {
            let files: Vec<String> = context
                .inventory
                .manifests
                .iter()
                .filter(|file| {
                    let name = file.rsplit('/').next().unwrap_or(file).to_lowercase();
                    name.starts_with("dockerfile") || name.ends_with(".dockerfile")
                })
                .map(|file| shown(&context.root.join(file)))
                .collect();
            if files.is_empty() {
                return None;
            }
            let mut args = args(&["--format", "json", "--no-fail"]);
            args.extend(files);
            Some(Invocation {
                args,
                output_file: None,
            })
        },
        parse: parsers::hadolint,
    },
    Scanner {
        id: "osv-scanner",
        label: "osv-scanner · dependencies",
        surfaces: &["supply-chain"],
        egress: &["api.osv.dev", "osv.dev"],
        dynamic: false,
        // No package sources found in the project.
        empty_exit_codes: &[128],
        invocation: |context| {
            Some(Invocation {
                args: args(&[
                    "scan",
                    "source",
                    "--recursive",
                    "--format",
                    "json",
                    &shown(context.root),
                ]),
                output_file: None,
            })
        },
        parse: parsers::osv,
    },
    Scanner {
        id: "trivy",
        label: "trivy · Dockerfile, IaC, Kubernetes",
        surfaces: &[],
        // Misconfiguration only: its rules are built into the binary, so it needs neither the
        // 1.6 GB vulnerability database nor a network. Dependency advisories are osv-scanner's.
        egress: &[],
        dynamic: false,
        empty_exit_codes: &[],
        invocation: |context| {
            let report = context.scratch.join("trivy.sarif");
            Some(Invocation {
                args: args(&[
                    "fs",
                    "--quiet",
                    "--no-progress",
                    "--skip-version-check",
                    "--skip-check-update",
                    "--scanners",
                    "misconfig",
                    "--format",
                    "sarif",
                    "--output",
                    &shown(&report),
                    &shown(context.root),
                ]),
                output_file: Some(report),
            })
        },
        parse: parsers::sarif,
    },
    Scanner {
        id: "nuclei",
        label: "nuclei · running app",
        surfaces: &["web", "api"],
        egress: &[],
        dynamic: true,
        empty_exit_codes: &[],
        invocation: |context| {
            let (target, templates) = context.dynamic?;
            let report = context.scratch.join("nuclei.jsonl");
            Some(Invocation {
                args: args(&[
                    "-u",
                    &target.url(),
                    "-jsonl",
                    "-o",
                    &shown(&report),
                    "-silent",
                    "-nc",
                    // No update check and no out-of-band callbacks; redirects are not followed.
                    "-duc",
                    "-ni",
                    "-t",
                    &shown(templates),
                    // Read-only HTTP checks, never the intrusive, fuzzing or brute-force ones.
                    "-pt",
                    "http",
                    // No `cve`: those are about other products and take most of the time.
                    "-tags",
                    "tech,exposure,misconfig",
                    "-etags",
                    "dos,fuzz,intrusive,bruteforce,brute-force",
                    // The target is the person's own app on localhost.
                    "-rl",
                    "150",
                    "-c",
                    "30",
                    "-timeout",
                    "5",
                    "-retries",
                    "0",
                    "-mhe",
                    "10",
                ]),
                output_file: Some(report),
            })
        },
        parse: |report, _root| parsers::nuclei(report),
    },
];

pub(super) fn find(id: &str) -> Option<&'static Scanner> {
    SCANNERS.iter().find(|scanner| scanner.id == id)
}

/// The scanners worth running for this project.
pub(super) fn applicable(inventory: &Inventory) -> Vec<&'static str> {
    SCANNERS
        .iter()
        .filter(|scanner| {
            scanner.surfaces.is_empty()
                || inventory
                    .surfaces
                    .iter()
                    .any(|surface| scanner.surfaces.contains(&surface.as_str()))
        })
        .map(|scanner| scanner.id)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn inventory(surfaces: &[&str]) -> Inventory {
        Inventory {
            surfaces: surfaces.iter().map(|s| (*s).to_string()).collect(),
            ..Inventory::default()
        }
    }

    #[test]
    fn runs_the_secret_and_config_scanners_always_and_the_rest_for_their_surfaces() {
        assert_eq!(applicable(&inventory(&[])), ["gitleaks", "trivy"]);
        assert_eq!(
            applicable(&inventory(&["web", "container", "supply-chain"])),
            ["gitleaks", "hadolint", "osv-scanner", "trivy", "nuclei"]
        );
    }

    #[test]
    fn nuclei_needs_a_target_and_keeps_to_the_safe_profile() {
        let nuclei = find("nuclei").unwrap();
        let target = LocalTarget {
            port: 3000,
            ipv6: true,
        };
        let inventory = inventory(&["web"]);
        let mut context = Context {
            root: Path::new("/p"),
            scratch: Path::new("/s"),
            inventory: &inventory,
            dynamic: None,
        };
        assert!((nuclei.invocation)(&context).is_none());
        context.dynamic = Some((&target, Path::new("/t")));
        let args = (nuclei.invocation)(&context).unwrap().args;
        let after = |flag: &str| &args[args.iter().position(|a| a == flag).unwrap() + 1];
        assert_eq!(after("-u"), "http://[::1]:3000");
        assert_eq!(target.bridged().url(), "http://127.0.0.1:3000");
        assert_eq!(after("-t"), "/t");
        for excluded in ["dos", "fuzz", "intrusive", "bruteforce"] {
            assert!(after("-etags").split(',').any(|tag| tag == excluded));
        }
        assert!(args.contains(&"-duc".into()) && args.contains(&"-ni".into()));
    }
}
