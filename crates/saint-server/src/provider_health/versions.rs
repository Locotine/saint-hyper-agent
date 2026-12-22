//! Versions that provider CLIs print (TypeScript `cliVersion.ts`).

use std::cmp::Ordering;
use std::sync::LazyLock;

use regex::Regex;

static PRINTED: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\bv?(\d+\.\d+(?:\.\d+)?(?:-[0-9A-Za-z.-]+)?)\b").expect("version pattern")
});

/// The first version in a CLI's output, with a patch number.
pub(super) fn find(output: &str) -> Option<String> {
    let found = &PRINTED.captures(output)?[1];
    let (main, pre) = found.split_once('-').unwrap_or((found, ""));
    let patch = if main.matches('.').count() == 1 {
        ".0"
    } else {
        ""
    };
    let dash = if pre.is_empty() { "" } else { "-" };
    Some(format!("{main}{patch}{dash}{pre}"))
}

fn parse(version: &str) -> Option<([u64; 3], Vec<&str>)> {
    let version = version.trim().trim_start_matches('v');
    let (main, pre) = version.split_once('-').unwrap_or((version, ""));
    let numbers: Vec<u64> = main
        .split('.')
        .map(|part| part.parse().ok())
        .collect::<Option<_>>()?;
    let pre = pre.split('.').filter(|part| !part.is_empty()).collect();
    Some((numbers.try_into().ok()?, pre))
}

/// Semver order: a prerelease comes before its release.
pub(super) fn compare(left: &str, right: &str) -> Ordering {
    let (Some((left_main, left_pre)), Some((right_main, right_pre))) = (parse(left), parse(right))
    else {
        return left.cmp(right);
    };
    let pre = match (left_pre.is_empty(), right_pre.is_empty()) {
        (true, _) | (_, true) => left_pre.is_empty().cmp(&right_pre.is_empty()),
        _ => {
            let parts = left_pre.iter().zip(&right_pre);
            let differs = parts.map(|(l, r)| match (l.parse::<u64>(), r.parse::<u64>()) {
                (Ok(l), Ok(r)) => l.cmp(&r),
                (Ok(_), Err(_)) => Ordering::Less,
                (Err(_), Ok(_)) => Ordering::Greater,
                _ => l.cmp(r),
            });
            differs
                .into_iter()
                .find(|order| order.is_ne())
                .unwrap_or_else(|| left_pre.len().cmp(&right_pre.len()))
        }
    };
    left_main.cmp(&right_main).then(pre)
}

/// Whether a printed version is at least `minimum`. An unknown one is not.
pub(super) fn at_least(version: Option<&str>, minimum: &str) -> bool {
    version.is_some_and(|version| compare(version, minimum).is_ge())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions_are_found_and_ordered_as_semver() {
        for (output, expected) in [
            ("codex-cli 0.169.0\n", Some("0.169.0")),
            ("2.1.111 (Claude Code)", Some("2.1.111")),
            ("agy v1.5", Some("1.5.0")),
            ("codex 0.124.0-alpha.2", Some("0.124.0-alpha.2")),
            ("no version here", None),
        ] {
            assert_eq!(find(output).as_deref(), expected, "{output}");
        }
        for pair in [
            ["0.99.0", "0.105.0"],
            ["1.0.0-alpha", "1.0.0"],
            ["1.0.0-alpha.2", "1.0.0-alpha.10"],
            ["1.0.0-1", "1.0.0-beta"],
            ["1.0.0-alpha", "1.0.0-alpha.1"],
        ] {
            assert!(compare(pair[0], pair[1]).is_lt(), "{pair:?}");
            assert!(compare(pair[1], pair[0]).is_gt(), "{pair:?}");
        }
        assert!(at_least(Some("1.5.4"), "1.5.4"));
        assert!(!at_least(None, "1.5.4"));
    }
}
