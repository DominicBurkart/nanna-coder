use std::collections::{BTreeMap, BTreeSet};

use serde::Deserialize;

#[derive(Deserialize)]
struct Metadata {
    packages: Vec<Package>,
}

#[derive(Deserialize)]
struct Package {
    name: String,
    version: String,
    publish: Option<Vec<String>>,
    dependencies: Vec<Dependency>,
}

#[derive(Deserialize)]
struct Dependency {
    name: String,
    req: String,
    kind: Option<String>,
    path: Option<String>,
}

#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub enum OrderError {
    #[error("cargo metadata is not understood: {0}")]
    Metadata(String),
    #[error("the workspace has no publishable crate")]
    Empty,
    #[error("{name} is at version {found}, not {wanted}")]
    Version {
        name: String,
        found: String,
        wanted: String,
    },
    #[error("{from} depends on {to}, which is not published")]
    Unpublished { from: String, to: String },
    #[error("dependency cycle among {0}")]
    Cycle(String),
}

fn publishable(package: &Package) -> bool {
    package
        .publish
        .as_ref()
        .is_none_or(|registries| registries.iter().any(|r| r == "crates-io"))
}

fn needed_on_registry(dependency: &Dependency) -> bool {
    let versionless_dev = dependency.kind.as_deref() == Some("dev") && dependency.req == "*";
    dependency.path.is_some() && !versionless_dev
}

pub fn publish_order(metadata: &str, version: &str) -> Result<Vec<String>, OrderError> {
    let metadata: Metadata =
        serde_json::from_str(metadata).map_err(|e| OrderError::Metadata(e.to_string()))?;
    let packages: Vec<&Package> = metadata
        .packages
        .iter()
        .filter(|p| publishable(p))
        .collect();
    if packages.is_empty() {
        return Err(OrderError::Empty);
    }
    let names: BTreeSet<&str> = packages.iter().map(|p| p.name.as_str()).collect();
    let mut waiting: BTreeMap<&str, BTreeSet<&str>> = BTreeMap::new();
    for package in &packages {
        if package.version != version {
            return Err(OrderError::Version {
                name: package.name.clone(),
                found: package.version.clone(),
                wanted: version.to_string(),
            });
        }
        let mut needs = BTreeSet::new();
        for dependency in &package.dependencies {
            if !needed_on_registry(dependency) || dependency.name == package.name {
                continue;
            }
            if !names.contains(dependency.name.as_str()) {
                return Err(OrderError::Unpublished {
                    from: package.name.clone(),
                    to: dependency.name.clone(),
                });
            }
            needs.insert(dependency.name.as_str());
        }
        waiting.insert(package.name.as_str(), needs);
    }
    let mut order = Vec::new();
    while !waiting.is_empty() {
        let Some(next) = waiting
            .iter()
            .find(|(_, needs)| needs.is_empty())
            .map(|(name, _)| *name)
        else {
            let stuck: Vec<&str> = waiting.keys().copied().collect();
            return Err(OrderError::Cycle(stuck.join(", ")));
        };
        waiting.remove(next);
        for needs in waiting.values_mut() {
            needs.remove(next);
        }
        order.push(next.to_string());
    }
    Ok(order)
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;
    use serde_json::{json, Value};

    fn package(name: &str, deps: Vec<Value>) -> Value {
        json!({"name": name, "version": "0.1.0", "publish": null, "dependencies": deps})
    }

    fn dep(name: &str, req: &str, kind: Option<&str>) -> Value {
        json!({"name": name, "req": req, "kind": kind, "path": "/w"})
    }

    fn order(packages: Vec<Value>) -> Result<Vec<String>, OrderError> {
        publish_order(&json!({ "packages": packages }).to_string(), "0.1.0")
    }

    #[test]
    fn dependencies_come_first_and_ties_are_alphabetical() {
        let mut hidden = package("xtask", vec![dep("app", "^0.1.0", None)]);
        hidden["publish"] = json!([]);
        let registry = json!({"name": "serde", "req": "^1", "kind": null, "path": null});
        let result = order(vec![
            package(
                "app",
                vec![
                    dep("zed", "^0.1.0", None),
                    dep("lib", "^0.1.0", Some("build")),
                    dep("app", "*", Some("dev")),
                    dep("xtask", "*", Some("dev")),
                    registry,
                ],
            ),
            package("zed", vec![]),
            package("lib", vec![]),
            hidden,
        ]);
        assert_eq!(result.unwrap(), ["lib", "zed", "app"]);
    }

    #[test]
    fn a_versioned_dev_dependency_must_be_published_first() {
        let result = order(vec![
            package("a", vec![dep("b", "^0.1.0", Some("dev"))]),
            package("b", vec![]),
        ]);
        assert_eq!(result.unwrap(), ["b", "a"]);
    }

    #[test]
    fn a_crate_limited_to_another_registry_is_not_published() {
        let mut private = package("private", vec![]);
        private["publish"] = json!(["elsewhere"]);
        let mut public = package("public", vec![]);
        public["publish"] = json!(["crates-io"]);
        assert_eq!(order(vec![private, public]).unwrap(), ["public"]);
    }

    #[test]
    fn every_broken_workspace_is_refused_with_its_reason() {
        let cycle = order(vec![
            package("a", vec![dep("b", "^0.1.0", None)]),
            package("b", vec![dep("a", "^0.1.0", None)]),
        ]);
        assert_eq!(cycle, Err(OrderError::Cycle("a, b".to_string())));
        let missing = order(vec![package("a", vec![dep("b", "^0.1.0", None)])]);
        assert_eq!(
            missing.unwrap_err().to_string(),
            "a depends on b, which is not published"
        );
        let mut old = package("a", vec![]);
        old["version"] = json!("0.0.9");
        assert_eq!(
            order(vec![old]).unwrap_err().to_string(),
            "a is at version 0.0.9, not 0.1.0"
        );
        assert_eq!(order(vec![]), Err(OrderError::Empty));
        assert!(matches!(
            publish_order("not json", "0.1.0"),
            Err(OrderError::Metadata(_))
        ));
    }

    proptest! {
        #[test]
        fn every_crate_appears_once_after_all_of_its_dependencies(
            edges in proptest::collection::vec(any::<bool>(), 36),
            labels in Just((0..6).collect::<Vec<usize>>()).prop_shuffle(),
        ) {
            let name = |i: usize| format!("c{}", labels[i]);
            let needs = |i: usize| (0..i).filter(|j| edges[i * 6 + j]).collect::<Vec<_>>();
            let packages = (0..6)
                .map(|i| {
                    let deps = needs(i).iter().map(|j| dep(&name(*j), "^0.1.0", None)).collect();
                    package(&name(i), deps)
                })
                .collect();
            let order = order(packages).unwrap();
            prop_assert_eq!(order.len(), 6);
            let at = |i: usize| order.iter().position(|n| *n == name(i));
            for i in 0..6 {
                for j in needs(i) {
                    prop_assert!(at(j) < at(i));
                }
            }
        }
    }
}
