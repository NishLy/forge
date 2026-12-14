//! Validation of the step graph: known dependencies, safe output paths, no cycles.

use super::Step;
use super::cache::safe_rel;
use anyhow::{Context, Result, bail};
use std::collections::{BTreeMap, HashMap};

pub fn check(steps: &BTreeMap<String, Step>) -> Result<()> {
    for (name, s) in steps {
        for d in &s.deps {
            if !steps.contains_key(d) {
                bail!("step {name}: unknown dependency {d}");
            }
        }
        for o in &s.outputs {
            safe_rel(o).with_context(|| format!("step {name}: output"))?;
        }
    }
    let mut state = HashMap::new(); // name -> false while visiting, true when done
    let mut path = Vec::new();
    for name in steps.keys() {
        visit(steps, name, &mut state, &mut path)?;
    }
    Ok(())
}

fn visit<'a>(
    steps: &'a BTreeMap<String, Step>,
    name: &'a str,
    state: &mut HashMap<&'a str, bool>,
    path: &mut Vec<&'a str>,
) -> Result<()> {
    match state.get(name) {
        Some(true) => return Ok(()),
        Some(false) => {
            let start = path.iter().position(|p| *p == name).unwrap_or(0);
            bail!("dependency cycle: {} -> {name}", path[start..].join(" -> "));
        }
        None => {}
    }
    state.insert(name, false);
    path.push(name);
    for d in &steps[name].deps {
        visit(steps, d, state, path)?;
    }
    path.pop();
    state.insert(name, true);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn graph(edges: &[(&str, &[&str])]) -> BTreeMap<String, Step> {
        let step = |deps: &[&str]| Step { cmd: "true".into(), deps: deps.iter().map(|d| d.to_string()).collect(), ..Default::default() };
        edges.iter().map(|(n, d)| (n.to_string(), step(d))).collect()
    }

    #[test]
    fn reports_cycle_path() {
        let err = check(&graph(&[("a", &["b"]), ("b", &["c"]), ("c", &["a"]), ("d", &[])])).unwrap_err().to_string();
        assert_eq!(err, "dependency cycle: a -> b -> c -> a");
        let err = check(&graph(&[("x", &["y"]), ("y", &["y"])])).unwrap_err().to_string();
        assert_eq!(err, "dependency cycle: y -> y");
    }

    #[test]
    fn accepts_diamond_rejects_unknown_and_unsafe() {
        check(&graph(&[("a", &[]), ("b", &["a"]), ("c", &["a"]), ("d", &["b", "c"])])).unwrap();
        assert!(check(&graph(&[("a", &["zz"])])).unwrap_err().to_string().contains("unknown dependency"));
        let mut g = graph(&[("a", &[])]);
        g.get_mut("a").unwrap().outputs = vec!["../escape".into()];
        assert!(check(&g).is_err());
    }
}
