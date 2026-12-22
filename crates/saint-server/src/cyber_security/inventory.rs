//! Detect phase of an assessment (TypeScript `cyberSecurity/repoInventory.ts`): fingerprints a
//! repo from its file names and dependency manifests, with no model involved, so the audit runs
//! only for the surfaces the repo really has.

use std::collections::{BTreeSet, VecDeque};
use std::path::Path;

use serde::{Deserialize, Serialize};

const MAX_FILES: usize = 6_000;
const MAX_DEPTH: usize = 7;
const MAX_MANIFESTS: usize = 40;
const MAX_MANIFEST_CHARS: usize = 200_000;
const MAX_MARKERS: usize = 30;

const SKIPPED_FOLDERS: [&str; 13] = [
    ".git",
    "node_modules",
    "dist",
    "build",
    "target",
    "vendor",
    ".next",
    ".venv",
    "venv",
    "__pycache__",
    ".cache",
    "coverage",
    ".turbo",
];

const MANIFESTS: [&str; 12] = [
    "package.json",
    "requirements.txt",
    "pyproject.toml",
    "pipfile",
    "go.mod",
    "cargo.toml",
    "pom.xml",
    "build.gradle",
    "build.gradle.kts",
    "gemfile",
    "composer.json",
    "pubspec.yaml",
];

/// Every surface, in the order an inventory lists them.
pub(super) const SURFACES: [&str; 17] = [
    "web",
    "api",
    "auth",
    "crypto",
    "container",
    "k8s",
    "cloud",
    "cicd",
    "supply-chain",
    "ai",
    "mobile",
    "iot",
    "native",
    "scripts",
    "exposure",
    "network",
    "directory",
];

/// A dependency, the framework it names, the surfaces it implies, and whether it also counts as
/// part of a longer name (`@scope/x-y`).
type Signal = (
    &'static str,
    Option<&'static str>,
    &'static [&'static str],
    bool,
);
const SIGNALS: &[Signal] = &[
    ("express", Some("Express"), &["web", "api"], false),
    ("fastify", Some("Fastify"), &["api"], false),
    ("koa", Some("Koa"), &["api"], false),
    ("hono", Some("Hono"), &["api"], false),
    ("@nestjs/", Some("NestJS"), &["api"], true),
    ("next", Some("Next.js"), &["web"], false),
    ("react-dom", Some("React"), &["web"], false),
    ("vue", Some("Vue"), &["web"], false),
    ("svelte", Some("Svelte"), &["web"], true),
    ("@angular/core", Some("Angular"), &["web"], false),
    ("django", Some("Django"), &["web"], false),
    ("djangorestframework", None, &["api"], false),
    ("flask", Some("Flask"), &["web", "api"], false),
    ("fastapi", Some("FastAPI"), &["api"], false),
    ("rails", Some("Rails"), &["web"], false),
    ("laravel", Some("Laravel"), &["web"], true),
    ("spring-boot", Some("Spring Boot"), &["web", "api"], true),
    ("gin-gonic", Some("Gin"), &["api"], true),
    ("axum", Some("Axum"), &["api"], false),
    ("actix-web", Some("Actix"), &["api"], false),
    ("graphql", Some("GraphQL"), &["api"], true),
    ("jsonwebtoken", None, &["auth"], false),
    ("jose", None, &["auth"], false),
    ("passport", Some("Passport"), &["auth"], true),
    ("next-auth", Some("NextAuth"), &["auth"], false),
    ("oauth", None, &["auth"], true),
    ("pyjwt", None, &["auth"], false),
    ("authlib", None, &["auth"], false),
    ("bcrypt", None, &["crypto"], true),
    ("argon2", None, &["crypto"], true),
    ("node-forge", None, &["crypto"], false),
    ("crypto-js", None, &["crypto"], false),
    ("cryptography", None, &["crypto"], false),
    ("pycryptodome", None, &["crypto"], true),
    ("tweetnacl", None, &["crypto"], false),
    ("libsodium", None, &["crypto"], true),
    ("aws-sdk", None, &["cloud"], true),
    ("boto3", None, &["cloud"], false),
    ("google-cloud", None, &["cloud"], true),
    ("azure", None, &["cloud"], true),
    ("openai", None, &["ai"], true),
    ("anthropic", None, &["ai"], true),
    ("langchain", Some("LangChain"), &["ai"], true),
    ("llama-index", None, &["ai"], true),
    ("llamaindex", None, &["ai"], true),
    ("transformers", None, &["ai"], true),
    ("@ai-sdk/", None, &["ai"], true),
    ("react-native", Some("React Native"), &["mobile"], false),
    ("ldap", None, &["directory"], true),
    ("kerberos", None, &["directory"], true),
];

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub(super) struct Inventory {
    pub languages: Vec<String>,
    pub frameworks: Vec<String>,
    pub surfaces: Vec<String>,
    pub manifests: Vec<String>,
}

fn language_of(extension: &str) -> Option<&'static str> {
    Some(match extension {
        "ts" | "tsx" => "TypeScript",
        "js" | "jsx" | "mjs" | "cjs" => "JavaScript",
        "py" => "Python",
        "go" => "Go",
        "rs" => "Rust",
        "java" => "Java",
        "kt" => "Kotlin",
        "rb" => "Ruby",
        "php" => "PHP",
        "cs" => "C#",
        "swift" => "Swift",
        "c" | "cc" | "cpp" | "h" => "C/C++",
        "ex" | "exs" => "Elixir",
        _ => return None,
    })
}

fn is_yaml(name: &str) -> bool {
    name.ends_with(".yml") || name.ends_with(".yaml")
}

/// The surfaces a file is evidence of by its name; these files are the inventory's manifests.
fn surfaces_of_file(file: &str, name: &str, extension: &str) -> Vec<&'static str> {
    let lower = file.to_lowercase();
    let folders: Vec<&str> = lower.split('/').rev().skip(1).collect();
    let stem = name.rsplit_once('.').map_or(name, |(stem, _)| stem);
    let mut found = Vec::new();
    let mut mark = |surface, evidence: bool| {
        if evidence {
            found.push(surface);
        }
    };
    mark(
        "container",
        name == "dockerfile"
            || name.starts_with("dockerfile.")
            || (is_yaml(name) && (stem == "compose" || name.starts_with("docker-compose"))),
    );
    mark(
        "k8s",
        matches!(name, "chart.yaml" | "kustomization.yaml")
            || folders
                .iter()
                .any(|f| matches!(*f, "k8s" | "kubernetes" | "helm" | "charts")),
    );
    mark(
        "cloud",
        matches!(extension, "tf" | "tfvars")
            || matches!(
                name,
                "serverless.yml" | "serverless.yaml" | "cdk.json" | "pulumi.yaml"
            ),
    );
    mark(
        "cicd",
        (is_yaml(name) && folders.starts_with(&["workflows", ".github"]))
            || matches!(
                name,
                ".gitlab-ci.yml"
                    | "jenkinsfile"
                    | "azure-pipelines.yml"
                    | "bitbucket-pipelines.yml"
            )
            || (name == "config.yml" && folders.first() == Some(&".circleci")),
    );
    mark(
        "mobile",
        matches!(name, "androidmanifest.xml" | "info.plist" | "pubspec.yaml")
            || folders.iter().any(|folder| folder.ends_with(".xcodeproj")),
    );
    mark(
        "iot",
        matches!(name, "platformio.ini" | "sdkconfig") || extension == "ino",
    );
    mark(
        "scripts",
        matches!(extension, "sh" | "bash" | "service" | "timer")
            || matches!(name, "sudoers" | "crontab"),
    );
    mark(
        "exposure",
        (name.starts_with(".env") && !matches!(extension, "example" | "sample" | "template"))
            || matches!(
                extension,
                "map" | "bak" | "old" | "pem" | "key" | "p12" | "pfx" | "dump"
            )
            || matches!(name, "id_rsa" | "id_ed25519" | ".htpasswd"),
    );
    mark(
        "network",
        matches!(
            name,
            "nginx.conf" | "httpd.conf" | "apache2.conf" | "haproxy.cfg" | "caddyfile"
        ) || (is_yaml(name) && matches!(stem, "envoy" | "traefik")),
    );
    mark(
        "api",
        extension == "proto"
            || (matches!(stem, "openapi" | "swagger") && (is_yaml(name) || extension == "json")),
    );
    found
}

/// Whether `text` names the package; a strict needle must not be part of a longer name.
fn names_package(text: &str, needle: &str, loose: bool) -> bool {
    let part_of_name = |byte: Option<&u8>| {
        byte.is_some_and(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"_-".contains(b))
    };
    let bytes = text.as_bytes();
    text.match_indices(needle).any(|(start, _)| {
        let before = start.checked_sub(1).and_then(|index| bytes.get(index));
        loose || (!part_of_name(before) && !part_of_name(bytes.get(start + needle.len())))
    })
}

/// `files` are repo-relative paths with `/`; `manifests` pairs a manifest's path with its text.
/// The same repo always gives the same inventory.
fn classify(files: &[String], manifests: &[(String, String)]) -> Inventory {
    let mut languages = BTreeSet::new();
    let mut frameworks = BTreeSet::new();
    let mut surfaces = BTreeSet::new();
    let mut markers = BTreeSet::new();
    let mut mark = |file: &str| {
        if markers.len() < MAX_MARKERS {
            markers.insert(file.to_string());
        }
    };
    for file in files {
        let name = file.rsplit('/').next().unwrap_or(file).to_lowercase();
        let extension = name.rsplit_once('.').map_or("", |(_, extension)| extension);
        languages.extend(language_of(extension));
        for surface in surfaces_of_file(file, &name, extension) {
            surfaces.insert(surface);
            mark(file);
        }
        if matches!(
            extension,
            "c" | "cc" | "cpp" | "cxx" | "h" | "hpp" | "rs" | "zig"
        ) {
            surfaces.insert("native");
        }
        if matches!(
            extension,
            "html" | "ejs" | "hbs" | "pug" | "vue" | "svelte" | "erb" | "twig"
        ) {
            surfaces.insert("web");
        }
    }
    for (manifest, text) in manifests {
        surfaces.insert("supply-chain");
        mark(manifest);
        let text = text.to_lowercase();
        for (needle, framework, implied, loose) in SIGNALS {
            if names_package(&text, needle, *loose) {
                frameworks.extend(*framework);
                surfaces.extend(*implied);
            }
        }
    }
    let owned = |names: BTreeSet<&str>| names.into_iter().map(str::to_string).collect();
    Inventory {
        languages: owned(languages),
        frameworks: owned(frameworks),
        surfaces: SURFACES
            .iter()
            .filter(|surface| surfaces.contains(*surface))
            .map(|surface| (*surface).to_string())
            .collect(),
        manifests: markers.into_iter().collect(),
    }
}

/// Walks `root` within limits, skipping dependency and build folders and never following links.
pub(super) fn detect(root: &Path) -> std::io::Result<Inventory> {
    // An unreadable project must not look like an empty, clean one.
    std::fs::read_dir(root)?;
    let mut files = Vec::new();
    let mut queue = VecDeque::from([(String::new(), 0)]);
    while let Some((folder, depth)) = queue.pop_front() {
        if files.len() >= MAX_FILES {
            break;
        }
        let Ok(entries) = std::fs::read_dir(root.join(&folder)) else {
            continue;
        };
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            let relative = if folder.is_empty() {
                name.clone()
            } else {
                format!("{folder}/{name}")
            };
            match entry.file_type() {
                Ok(kind) if kind.is_dir() => {
                    if depth < MAX_DEPTH && !SKIPPED_FOLDERS.contains(&name.as_str()) {
                        queue.push_back((relative, depth + 1));
                    }
                }
                Ok(kind) if kind.is_file() && files.len() < MAX_FILES => files.push(relative),
                _ => {}
            }
        }
    }
    files.sort();
    let manifests: Vec<(String, String)> = files
        .iter()
        .filter(|file| {
            let name = file.rsplit('/').next().unwrap_or(file).to_lowercase();
            MANIFESTS.contains(&name.as_str())
        })
        .filter_map(|file| {
            let bytes = read_start(&root.join(file), MAX_MANIFEST_CHARS).ok()?;
            Some((file.clone(), String::from_utf8_lossy(&bytes).into_owned()))
        })
        .take(MAX_MANIFESTS)
        .collect();
    Ok(classify(&files, &manifests))
}

pub(super) fn read_start(path: &Path, max: usize) -> std::io::Result<Vec<u8>> {
    use std::io::Read;
    let mut bytes = Vec::new();
    std::fs::File::open(path)?
        .take(max as u64)
        .read_to_end(&mut bytes)?;
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn classify_repo(files: &[&str], package_json: Option<&str>) -> Inventory {
        let files: Vec<String> = files.iter().map(|file| (*file).to_string()).collect();
        let manifests: Vec<(String, String)> = package_json
            .map(|text| ("package.json".to_string(), text.to_string()))
            .into_iter()
            .collect();
        classify(&files, &manifests)
    }

    #[test]
    fn finds_the_surfaces_of_a_node_web_app() {
        let inventory = classify_repo(
            &["package.json", "src/server.ts", "src/app.tsx"],
            Some(
                r#"{"dependencies":{"express":"^4","next":"14","jsonwebtoken":"9","react-dom":"18"}}"#,
            ),
        );
        assert_eq!(inventory.languages, ["TypeScript"]);
        assert_eq!(inventory.frameworks, ["Express", "Next.js", "React"]);
        assert_eq!(inventory.surfaces, ["web", "api", "auth", "supply-chain"]);
        assert_eq!(inventory.manifests, ["package.json"]);
    }

    #[test]
    fn finds_surfaces_from_marker_files() {
        let infra = classify_repo(
            &[
                "Dockerfile",
                "deploy/k8s/app.yaml",
                "infra/main.tf",
                ".github/workflows/ci.yml",
                "main.go",
            ],
            None,
        );
        assert_eq!(infra.languages, ["Go"]);
        assert_eq!(infra.surfaces, ["container", "k8s", "cloud", "cicd"]);
        let native = classify_repo(
            &[
                "src/parser.c",
                "deploy/install.sh",
                ".env",
                ".env.example",
                "app.js.map",
                "conf/nginx.conf",
            ],
            None,
        );
        assert_eq!(
            native.surfaces,
            ["native", "scripts", "exposure", "network"]
        );
        assert!(!native.manifests.contains(&".env.example".to_string()));
        assert!(classify_repo(&["notes.txt"], None).surfaces.is_empty());
    }

    #[test]
    fn a_longer_package_name_is_not_the_framework_it_contains() {
        let inventory = classify_repo(
            &["package.json"],
            Some(r#"{"dependencies":{"express-session":"1","nextjs-toast":"1"}}"#),
        );
        assert!(inventory.frameworks.is_empty());
        assert_eq!(inventory.surfaces, ["supply-chain"]);
        let inventory = classify_repo(
            &["package.json"],
            Some(r#"{"dependencies":{"ldapjs":"3"}}"#),
        );
        assert_eq!(inventory.surfaces, ["supply-chain", "directory"]);
    }

    #[test]
    fn a_missing_folder_is_an_error_not_an_empty_repo() {
        assert!(detect(Path::new("/does/not/exist")).is_err());
    }
}
