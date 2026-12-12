//! The layering rule (docs/architecture.md): a workspace crate depends only on workspace crates of a lower
//! layer. Binaries and the xtask sit above every layer. A workspace crate missing from [`TABLE`] fails the check,
//! so a new crate cannot skip it.

use serde_json::Value;

/// Package name and layer. Lower layers never depend on higher ones.
pub const TABLE: &[(&str, Layer)] = &[
    ("repixel-core", Layer::L(0)),
    ("repixel-image-io", Layer::L(1)),
    ("repixel-tiling", Layer::L(1)),
    ("repixel-upscale-candle", Layer::L(1)),
    ("repixel-upscale-burn", Layer::L(1)),
    ("repixel-upscale-diffusion", Layer::L(1)),
    ("repixel-faces", Layer::L(1)),
    ("repixel-inference", Layer::L(2)),
    ("repixel-enhancement", Layer::L(3)),
    ("repixel-engine", Layer::L(4)),
    ("repixel-ui-egui", Layer::L(5)),
    ("repixel", Layer::Exempt),
    ("repixel-cli", Layer::Exempt),
    ("repixel-android", Layer::Exempt),
    ("xtask", Layer::Exempt),
];

/// Where a crate sits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Layer {
    /// A layered library crate, L0 to L5.
    L(u8),
    /// Executables and tooling: may depend on anything, nothing depends on them.
    Exempt,
}

/// One workspace crate and its non-dev dependencies on other workspace crates.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Krate {
    pub name: String,
    pub deps: Vec<String>,
}

/// Every violation, one line each. Empty when the workspace obeys the rule.
pub fn check(crates: &[Krate]) -> Vec<String> {
    let layer = |name: &str| TABLE.iter().find(|(n, _)| *n == name).map(|&(_, l)| l);
    let mut problems = Vec::new();
    for krate in crates {
        let Some(own) = layer(&krate.name) else {
            problems.push(format!("{} has no layer: add it to xtask/src/layers.rs TABLE and docs/architecture.md", krate.name));
            continue;
        };
        for dep in &krate.deps {
            match (own, layer(dep)) {
                (_, None) => problems.push(format!("{} depends on {dep}, which has no layer", krate.name)),
                (_, Some(Layer::Exempt)) => problems.push(format!("{} depends on {dep}, an executable or tool", krate.name)),
                (Layer::Exempt, Some(Layer::L(_))) => {}
                (Layer::L(a), Some(Layer::L(b))) if b < a => {}
                (Layer::L(a), Some(Layer::L(b))) => {
                    problems.push(format!("{} (L{a}) depends on {dep} (L{b}): a crate may depend only on lower layers", krate.name))
                }
            }
        }
    }
    problems
}

/// The workspace crates from `cargo metadata --no-deps --format-version 1`.
pub fn from_metadata(metadata: &Value) -> Result<Vec<Krate>, String> {
    let packages = metadata.get("packages").and_then(Value::as_array).ok_or("cargo metadata has no packages")?;
    let names: Vec<&str> = packages.iter().filter_map(|p| p.get("name").and_then(Value::as_str)).collect();
    let mut crates = Vec::new();
    for p in packages {
        let name = p.get("name").and_then(Value::as_str).ok_or("a package without a name")?;
        let deps = p
            .get("dependencies")
            .and_then(Value::as_array)
            .map(|deps| {
                deps.iter()
                    .filter(|d| d.get("kind").and_then(Value::as_str) != Some("dev"))
                    .filter_map(|d| d.get("name").and_then(Value::as_str))
                    .filter(|d| names.contains(d))
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default();
        crates.push(Krate { name: name.to_owned(), deps });
    }
    Ok(crates)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn k(name: &str, deps: &[&str]) -> Krate {
        Krate { name: name.into(), deps: deps.iter().map(|d| (*d).into()).collect() }
    }

    #[test]
    fn downward_dependencies_pass() {
        assert!(check(&[k("repixel-engine", &["repixel-core", "repixel-inference"]), k("repixel", &["repixel-ui-egui"])]).is_empty());
    }

    #[test]
    fn upward_and_sideways_dependencies_fail() {
        assert_eq!(check(&[k("repixel-core", &["repixel-engine"])]).len(), 1);
        assert_eq!(check(&[k("repixel-engine", &["repixel-engine"])]).len(), 1);
    }

    #[test]
    fn unknown_crates_and_dependencies_on_binaries_fail() {
        assert_eq!(check(&[k("repixel-new", &[])]).len(), 1);
        assert_eq!(check(&[k("repixel-ui-egui", &["repixel-cli"])]).len(), 1);
    }
}
