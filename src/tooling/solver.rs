use pubgrub::{OfflineDependencyProvider, Range, resolve};
use std::collections::{HashMap, HashSet};

use crate::tooling::registry::{PodVersion, fetch_versions};

#[derive(Debug)]
pub enum SolverError {
    Unresolvable(String),
    Registry(String),
}

impl std::fmt::Display for SolverError {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        match self {
            SolverError::Unresolvable(msg) => write!(f, "dependency resolution failed: {}", msg),
            SolverError::Registry(msg) => write!(f, "registry error: {}", msg),
        }
    }
}
impl std::error::Error for SolverError {}

impl From<String> for SolverError {
    fn from(s: String) -> Self {
        SolverError::Registry(s)
    }
}

pub async fn resolve_tree(
    root_deps: &HashMap<String, String>,
    locked_deps: Option<HashMap<String, String>>,
    offline: bool,
) -> Result<Vec<PodVersion>, SolverError> {
    let mut registry_cache = HashMap::new();
    let mut to_fetch = Vec::new();
    for name in root_deps.keys() {
        to_fetch.push(name.clone());
    }

    while !to_fetch.is_empty() {
        let mut in_flight = Vec::new();
        let mut batch = std::collections::HashSet::new();

        while let Some(name) = to_fetch.pop() {
            if !registry_cache.contains_key(&name) && batch.insert(name.clone()) {
                in_flight.push(async move {
                    let res = fetch_versions(&name, offline).await;
                    (name, res)
                });
            }
        }

        let results = futures::future::join_all(in_flight).await;

        for (name, res) in results {
            let versions = res?;
            for v in &versions {
                for dep in &v.deps {
                    if !registry_cache.contains_key(&dep.name) && !batch.contains(&dep.name) {
                        to_fetch.push(dep.name.clone());
                    }
                }
            }
            registry_cache.insert(name, versions);
        }
    }

    let mut prerelease_tuples = HashSet::new();
    for req in root_deps.values() {
        collect_prerelease_tuples(req, &mut prerelease_tuples);
    }
    if let Some(locked) = &locked_deps {
        for version in locked.values() {
            collect_prerelease_tuples(version, &mut prerelease_tuples);
        }
    }
    for versions in registry_cache.values() {
        for v in versions {
            for dep in &v.deps {
                collect_prerelease_tuples(&dep.req, &mut prerelease_tuples);
            }
        }
    }

    let mut provider = OfflineDependencyProvider::<String, Range<semver::Version>>::new();
    let mut pod_versions_map: HashMap<(String, semver::Version), PodVersion> = HashMap::new();

    for (name, versions) in &registry_cache {
        for v in versions {
            if v.yanked {
                continue;
            }
            if let Ok(semver_parsed) = semver::Version::parse(&v.vers) {
                if !semver_parsed.pre.is_empty()
                    && !prerelease_tuples.contains(&(
                        semver_parsed.major,
                        semver_parsed.minor,
                        semver_parsed.patch,
                    ))
                {
                    continue;
                }
                pod_versions_map.insert((name.clone(), semver_parsed.clone()), v.clone());

                let mut deps_list = Vec::new();
                for dep in &v.deps {
                    let range = parse_range(&dep.req);
                    deps_list.push((dep.name.clone(), range));
                }

                provider.add_dependencies(name.clone(), semver_parsed, deps_list);
            }
        }
    }

    let root_sv = semver::Version::new(0, 0, 0);
    let mut root_reqs = Vec::new();
    for (name, req) in root_deps {
        root_reqs.push((name.clone(), parse_range(req)));
    }
    if let Some(locked) = locked_deps {
        for (name, vers) in locked {
            if let Ok(p) = semver::Version::parse(&vers) {
                root_reqs.push((name.clone(), Range::singleton(p)));
            }
        }
    }

    provider.add_dependencies("root".to_string(), root_sv.clone(), root_reqs);

    match resolve(&provider, "root".to_string(), root_sv) {
        Ok(solution) => {
            let mut final_pods = Vec::new();
            for (pkg, version) in solution {
                if pkg == "root" {
                    continue;
                }
                if let Some(pod_version) = pod_versions_map.get(&(pkg.clone(), version.clone())) {
                    final_pods.push(pod_version.clone());
                }
            }
            Ok(final_pods)
        }
        Err(e) => Err(SolverError::Unresolvable(format!("{:?}", e))),
    }
}

fn collect_prerelease_tuples(req: &str, out: &mut HashSet<(u64, u64, u64)>) {
    if let Ok(requirement) = semver::VersionReq::parse(req) {
        for cmp in &requirement.comparators {
            if !cmp.pre.is_empty() {
                out.insert((cmp.major, cmp.minor.unwrap_or(0), cmp.patch.unwrap_or(0)));
            }
        }
    }
}

fn parse_range(req: &str) -> Range<semver::Version> {
    use semver::{Op, Version, VersionReq};
    use std::ops::Bound;

    if req == "*" || req == "latest" {
        return Range::full();
    }
    if let Ok(v) = Version::parse(req) {
        return Range::singleton(v);
    }
    let Ok(requirement) = VersionReq::parse(req) else {
        return Range::full();
    };
    requirement
        .comparators
        .iter()
        .fold(Range::full(), |acc, cmp| {
            let mut lower = Version::new(cmp.major, cmp.minor.unwrap_or(0), cmp.patch.unwrap_or(0));
            lower.pre = cmp.pre.clone();
            let upper = |major: u64, minor: u64, patch: u64| Version::new(major, minor, patch);
            // semver treats `>I.J` as `>=I.(J+1).0` and `<=I.J` as `<I.(J+1).0`.
            let next_partial = || {
                if let Some(patch) = cmp.patch {
                    upper(cmp.major, cmp.minor.unwrap_or(0), patch.saturating_add(1))
                } else if let Some(minor) = cmp.minor {
                    upper(cmp.major, minor.saturating_add(1), 0)
                } else {
                    upper(cmp.major.saturating_add(1), 0, 0)
                }
            };
            let range = match cmp.op {
                Op::Greater if cmp.patch.is_none() => {
                    Range::from_range_bounds((Bound::Included(next_partial()), Bound::Unbounded))
                }
                Op::Greater => Range::from_range_bounds((Bound::Excluded(lower), Bound::Unbounded)),
                Op::GreaterEq => {
                    Range::from_range_bounds((Bound::Included(lower), Bound::Unbounded))
                }
                Op::Less => Range::from_range_bounds((Bound::Unbounded, Bound::Excluded(lower))),
                Op::LessEq if cmp.patch.is_none() => {
                    Range::from_range_bounds((Bound::Unbounded, Bound::Excluded(next_partial())))
                }
                Op::LessEq => Range::from_range_bounds((Bound::Unbounded, Bound::Included(lower))),
                Op::Exact | Op::Wildcard => {
                    let end = if cmp.patch.is_some() {
                        Bound::Included(lower.clone())
                    } else if let Some(minor) = cmp.minor {
                        Bound::Excluded(upper(cmp.major, minor.saturating_add(1), 0))
                    } else {
                        Bound::Excluded(upper(cmp.major.saturating_add(1), 0, 0))
                    };
                    Range::from_range_bounds((Bound::Included(lower), end))
                }
                Op::Tilde => {
                    let end = if let Some(minor) = cmp.minor {
                        Bound::Excluded(upper(cmp.major, minor.saturating_add(1), 0))
                    } else {
                        Bound::Excluded(upper(cmp.major.saturating_add(1), 0, 0))
                    };
                    Range::from_range_bounds((Bound::Included(lower), end))
                }
                Op::Caret => {
                    let end = if cmp.major > 0 {
                        upper(cmp.major.saturating_add(1), 0, 0)
                    } else if cmp.minor.is_none() {
                        upper(1, 0, 0)
                    } else if cmp.minor.unwrap() > 0 {
                        upper(0, cmp.minor.unwrap().saturating_add(1), 0)
                    } else if cmp.patch.is_none() {
                        upper(0, 1, 0)
                    } else {
                        upper(0, 0, cmp.patch.unwrap().saturating_add(1))
                    };
                    Range::from_range_bounds((Bound::Included(lower), Bound::Excluded(end)))
                }
                _ => Range::full(),
            };
            acc.intersection(&range)
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_range_wildcard_is_full() {
        let r = parse_range("*");
        assert_eq!(r, Range::full());
    }

    #[test]
    fn parse_range_latest_is_full() {
        let r = parse_range("latest");
        assert_eq!(r, Range::full());
    }

    #[test]
    fn parse_range_exact_version_is_singleton() {
        let r = parse_range("1.2.3");
        let expected = Range::singleton(semver::Version::new(1, 2, 3));
        assert_eq!(r, expected);
    }

    #[test]
    fn parse_range_invalid_is_full() {
        let r = parse_range("not-a-version");
        assert_eq!(r, Range::full());
    }

    #[test]
    fn parse_range_partial_version_is_caret_bounded() {
        let r = parse_range("1.2");
        assert_ne!(r, Range::full());
        assert!(r.contains(&semver::Version::new(1, 9, 0)));
        assert!(!r.contains(&semver::Version::new(2, 0, 0)));
    }

    #[test]
    fn parse_range_caret_is_bounded() {
        let r = parse_range("^1.2.3");
        assert!(r.contains(&semver::Version::new(1, 9, 0)));
        assert!(!r.contains(&semver::Version::new(2, 0, 0)));
    }

    #[test]
    fn parse_range_zero_major_caret_is_bounded_by_cargo_rules() {
        assert!(parse_range("^0").contains(&semver::Version::new(0, 9, 0)));
        assert!(parse_range("^0.0").contains(&semver::Version::new(0, 0, 2)));
        assert!(!parse_range("^0").contains(&semver::Version::new(1, 0, 0)));
        assert!(!parse_range("^0.0").contains(&semver::Version::new(0, 1, 0)));
    }

    #[test]
    fn parse_range_partial_greater_and_less_equal_follow_semver() {
        let greater = parse_range(">1.2");
        assert!(greater.contains(&semver::Version::new(1, 3, 0)));
        assert!(!greater.contains(&semver::Version::new(1, 2, 7)));
        let less_equal = parse_range("<=1.2");
        assert!(less_equal.contains(&semver::Version::new(1, 2, 7)));
        assert!(!less_equal.contains(&semver::Version::new(1, 3, 0)));
    }

    #[test]
    fn collect_prerelease_tuples_tracks_allowed_versions() {
        let mut tuples = HashSet::new();
        collect_prerelease_tuples("^1.2.3-alpha.1", &mut tuples);
        assert!(tuples.contains(&(1, 2, 3)));
    }

    #[test]
    fn parse_range_and_comparators_intersect() {
        let r = parse_range(">=1.0.0, <2.0.0");
        assert!(r.contains(&semver::Version::new(1, 9, 0)));
        assert!(!r.contains(&semver::Version::new(2, 0, 0)));
        assert!(!r.contains(&semver::Version::new(0, 9, 0)));
    }

    #[test]
    fn solver_error_unresolvable_display() {
        let e = SolverError::Unresolvable("conflict between A >=1.0 and B <0.5".into());
        let msg = format!("{e}");
        assert!(msg.contains("dependency resolution failed"));
        assert!(msg.contains("conflict between"));
    }

    #[test]
    fn solver_error_registry_display() {
        let e = SolverError::Registry("connection refused".into());
        let msg = format!("{e}");
        assert!(msg.contains("registry error"));
        assert!(msg.contains("connection refused"));
    }

    #[test]
    fn solver_error_from_string() {
        let e: SolverError = "timeout".to_string().into();
        match e {
            SolverError::Registry(msg) => assert_eq!(msg, "timeout"),
            _ => panic!("expected Registry variant"),
        }
    }
}
