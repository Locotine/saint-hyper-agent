//! The ids and labels of context window sizes: `200k`, `1m`.

/// The id of a size, as a model's options store it.
pub fn id(tokens: u64) -> String {
    if tokens % 1_000_000 == 0 {
        format!("{}m", tokens / 1_000_000)
    } else if tokens % 1_000 == 0 {
        format!("{}k", tokens / 1_000)
    } else {
        tokens.to_string()
    }
}

pub fn label(tokens: u64) -> String {
    id(tokens).replace('m', "M")
}

/// The size an id names. `auto` and anything else that is no size give `None`.
pub fn tokens(id: &str) -> Option<u64> {
    let id = id.trim().to_ascii_lowercase();
    let (number, unit) = match id.strip_suffix('m') {
        Some(number) => (number, 1_000_000),
        None => id.strip_suffix('k').map_or((id.as_str(), 1), |number| (number, 1_000)),
    };
    let number: u64 = number.parse().ok()?;
    number.checked_mul(unit).filter(|tokens| *tokens > 0)
}

/// Sizes worth offering between the smallest one Claude Code accepts and the model's largest.
const STEPS: [u64; 7] = [100_000, 200_000, 300_000, 400_000, 500_000, 750_000, 1_000_000];

/// The sizes to choose from for a model whose largest window is `largest`, smallest first:
/// round steps below it, and the sizes the provider itself `names`.
pub fn choices(names: &[u64], largest: u64) -> Vec<u64> {
    let mut sizes: Vec<u64> = STEPS.iter().chain(names).copied().collect();
    sizes.push(largest);
    sizes.retain(|size| *size > 0 && *size <= largest);
    sizes.sort_unstable();
    sizes.dedup();
    sizes
}

#[cfg(test)]
mod tests {
    #[test]
    fn choices_end_at_the_largest_window() {
        assert_eq!(super::choices(&[], 200_000), [100_000, 200_000]);
        assert_eq!(super::choices(&[64_000], 64_000), [64_000]);
        assert_eq!(
            super::choices(&[272_000, 1_000_000], 872_000),
            [100_000, 200_000, 272_000, 300_000, 400_000, 500_000, 750_000, 872_000]
        );
    }

    #[test]
    fn ids_name_sizes() {
        for (size, id, label) in [
            (200_000, "200k", "200k"),
            (1_000_000, "1m", "1M"),
            (872_000, "872k", "872k"),
            (131_072, "131072", "131072"),
        ] {
            assert_eq!(super::id(size), id);
            assert_eq!(super::label(size), label);
            assert_eq!(super::tokens(id), Some(size));
        }
        for id in ["auto", "", "0k", "m", "-1k"] {
            assert_eq!(super::tokens(id), None, "{id}");
        }
    }
}
