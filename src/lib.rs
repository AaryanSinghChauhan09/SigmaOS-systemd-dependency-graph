#![forbid(unsafe_code)]
// SPDX-License-Identifier: GPL-3.0-or-later
//! SigmaOS-systemd-dependency-graph: systemd unit dependency graph.
//!
//! Builds the dependency graph three ways:
//!
//! 1. **Live** — `systemctl show <unit> -p …` for Requires/Wants/
//!    BindsTo/PartOf/Conflicts/After/Before/WantedBy/RequiredBy,
//!    and `systemctl list-dependencies` for the tree view.
//! 2. **Static** — parse `[Unit]`/`[Install]` sections of unit
//!    files for After=/Before=/Requires=/Wants=/BindsTo=/PartOf=/
//!    Conflicts=/WantedBy=/RequiredBy= directives (with `!` prefix
//!    negation and `.d` drop-in awareness noted).
//! 3. **Graph ops** — adjacency, reverse edges, cycle detection,
//!    Graphviz DOT export.
//!
//! Env: `SIGMAOS_SYSTEMCTL` overrides the systemctl binary.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fs;
use std::io;
use std::path::PathBuf;
use std::process::Command;

// ================= dependency model =================

/// Dependency edge kinds (mirrors systemd.unit directives).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum DepKind {
    /// Requires= — hard requirement.
    Requires,
    /// Wants= — weak requirement.
    Wants,
    /// BindsTo= — bound lifetime.
    BindsTo,
    /// PartOf= — stop/restart propagation.
    PartOf,
    /// Conflicts= — mutual exclusion.
    Conflicts,
    /// After= — ordering.
    After,
    /// Before= — ordering (inverse of After).
    Before,
    /// WantedBy= (install) — inverse Wants.
    WantedBy,
    /// RequiredBy= (install) — inverse Requires.
    RequiredBy,
    /// Upholds= (newer systemd) — like Requires but no stop propagation.
    Upholds,
}

impl DepKind {
    /// Directive name in unit files.
    pub fn directive(self) -> &'static str {
        match self {
            DepKind::Requires => "Requires",
            DepKind::Wants => "Wants",
            DepKind::BindsTo => "BindsTo",
            DepKind::PartOf => "PartOf",
            DepKind::Conflicts => "Conflicts",
            DepKind::After => "After",
            DepKind::Before => "Before",
            DepKind::WantedBy => "WantedBy",
            DepKind::RequiredBy => "RequiredBy",
            DepKind::Upholds => "Upholds",
        }
    }

    /// Inverse kind (for WantedBy→Wants etc).
    pub fn inverse(self) -> Option<DepKind> {
        match self {
            DepKind::WantedBy => Some(DepKind::Wants),
            DepKind::RequiredBy => Some(DepKind::Requires),
            _ => None,
        }
    }

    /// Whether this is an ordering dep (After/Before) vs requirement.
    pub fn is_ordering(self) -> bool {
        matches!(self, DepKind::After | DepKind::Before)
    }

    /// Whether it's a conflict.
    pub fn is_conflict(self) -> bool {
        matches!(self, DepKind::Conflicts)
    }
}

/// One dependency edge: `from` depends-on `to` via `kind`.
/// (For WantedBy/RequiredBy stored as written; normalize on build.)
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct DepEdge {
    /// Source unit (the one declaring the directive).
    pub from: String,
    /// Target unit.
    pub to: String,
    /// Edge kind.
    pub kind: DepKind,
    /// Negative (`!` prefix) — ignore failures.
    pub negative: bool,
}

/// A unit's dependency set (normalized: all edges point from the
/// dependent to the dependency).
#[derive(Debug, Clone, Default)]
pub struct UnitDeps {
    /// unit name → edges out.
    pub edges: BTreeMap<String, Vec<DepEdge>>,
}

impl UnitDeps {
    /// Add an edge (normalizing WantedBy/RequiredBy to their
    /// requirement inverse when `normalize_install` is set).
    pub fn add(&mut self, edge: DepEdge) {
        self.edges.entry(edge.from.clone()).or_default().push(edge);
    }

    /// Dependencies of `unit` of a given kind.
    pub fn deps_of(&self, unit: &str, kind: DepKind) -> Vec<&str> {
        self.edges
            .get(unit)
            .map(|es| {
                es.iter()
                    .filter(|e| e.kind == kind)
                    .map(|e| e.to.as_str())
                    .collect()
            })
            .unwrap_or_default()
    }

    /// All units with an edge to `unit` (reverse lookup).
    pub fn rdeps_of(&self, unit: &str) -> Vec<(String, DepKind)> {
        let mut out = Vec::new();
        for (from, edges) in &self.edges {
            for e in edges {
                if e.to == unit {
                    out.push((from.clone(), e.kind));
                }
            }
        }
        out.sort();
        out.dedup();
        out
    }

    /// Units in the graph.
    pub fn units(&self) -> BTreeSet<String> {
        let mut s = BTreeSet::new();
        for (from, edges) in &self.edges {
            s.insert(from.clone());
            for e in edges {
                s.insert(e.to.clone());
            }
        }
        s
    }

    /// Find a cycle among ordering edges (After). Returns the cycle
    /// as a unit list if found.
    pub fn find_order_cycle(&self) -> Option<Vec<String>> {
        // DFS on After edges
        let mut color: BTreeMap<String, u8> = BTreeMap::new(); // 0=unvisited,1=in-stack,2=done
        let mut stack: Vec<String> = Vec::new();
        let units = self.units();
        for start in &units {
            if *color.get(start).unwrap_or(&0) != 0 {
                continue;
            }
            // iterative DFS
            let mut it_stack: Vec<(String, usize)> = vec![(start.clone(), 0)];
            color.insert(start.clone(), 1);
            stack.push(start.clone());
            while let Some((u, idx)) = it_stack.last_mut() {
                let nexts: Vec<String> = self
                    .deps_of(u, DepKind::After)
                    .iter()
                    .map(|s| s.to_string())
                    .collect();
                if *idx < nexts.len() {
                    let v = nexts[*idx].clone();
                    *idx += 1;
                    match color.get(&v).copied().unwrap_or(0) {
                        0 => {
                            color.insert(v.clone(), 1);
                            stack.push(v.clone());
                            it_stack.push((v, 0));
                        }
                        1 => {
                            // cycle: from v to u in stack
                            let pos = stack.iter().position(|x| x == &v).unwrap_or(0);
                            let mut cyc = stack[pos..].to_vec();
                            cyc.push(v);
                            return Some(cyc);
                        }
                        _ => {}
                    }
                } else {
                    color.insert(u.clone(), 2);
                    stack.pop();
                    it_stack.pop();
                }
            }
        }
        None
    }

    /// Export as Graphviz DOT.
    pub fn to_dot(&self) -> String {
        let mut out = String::from("digraph systemd {\n  rankdir=LR;\n");
        for e in self.edges.values().flatten() {
            let style = match e.kind {
                DepKind::Requires | DepKind::RequiredBy => "solid",
                DepKind::Wants | DepKind::WantedBy => "dashed",
                DepKind::Conflicts => "dotted",
                _ => "solid",
            };
            let color = if e.kind.is_ordering() {
                "gray"
            } else if e.kind.is_conflict() {
                "red"
            } else {
                "black"
            };
            out.push_str(&format!(
                "  \"{}\" -> \"{}\" [label=\"{}\", style={}, color={}];\n",
                e.from,
                e.to,
                e.kind.directive().to_lowercase(),
                style,
                color
            ));
        }
        out.push_str("}\n");
        out
    }
}

// ================= unit file parsing =================

/// Directives that declare dependencies (unit + install sections).
const DEP_DIRECTIVES: &[(&str, DepKind)] = &[
    ("Requires", DepKind::Requires),
    ("Wants", DepKind::Wants),
    ("BindsTo", DepKind::BindsTo),
    ("PartOf", DepKind::PartOf),
    ("Conflicts", DepKind::Conflicts),
    ("After", DepKind::After),
    ("Before", DepKind::Before),
    ("WantedBy", DepKind::WantedBy),
    ("RequiredBy", DepKind::RequiredBy),
    ("Upholds", DepKind::Upholds),
];

/// Parse dependency directives from unit file text.
/// `unit_name` is the unit the file belongs to; `[Install]` deps
/// are emitted with the file's unit as `from` and kind WantedBy/
/// RequiredBy (kept as-is — callers normalize).
pub fn parse_unit_deps(unit_name: &str, text: &str) -> Vec<DepEdge> {
    let mut edges = Vec::new();
    let mut section = String::new();
    for raw in text.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
            continue;
        }
        if line.starts_with('[') {
            section = line.trim_matches(|c| c == '[' || c == ']').to_string();
            continue;
        }
        // only [Unit] and [Install] carry dep directives
        if !matches!(section.as_str(), "Unit" | "Install") {
            continue;
        }
        let Some(eq) = line.find('=') else { continue };
        let key = line[..eq].trim();
        let value = line[eq + 1..].trim();
        for (dir, kind) in DEP_DIRECTIVES {
            if key == *dir {
                for tok in value.split_whitespace() {
                    let (neg, name) = if let Some(rest) = tok.strip_prefix('!') {
                        (true, rest)
                    } else {
                        (false, tok)
                    };
                    if name.is_empty() {
                        continue;
                    }
                    // strip trailing modifiers: unit@.service template
                    // instances are fine as-is; drop `.d` suffix noise
                    edges.push(DepEdge {
                        from: unit_name.to_string(),
                        to: name.to_string(),
                        kind: *kind,
                        negative: neg,
                    });
                }
            }
        }
    }
    edges
}

/// Scan a unit directory (`/etc/systemd/system`, `/usr/lib/systemd/system`,
/// `~/.config/systemd/user`) for *.service/*.socket/etc and build a
/// static dep graph. `dirs` in priority order — later dirs override
/// earlier for the same unit name (we keep first-seen? systemd uses
/// first-found in priority order; we take first).
pub fn graph_from_unit_dirs(dirs: &[PathBuf]) -> io::Result<UnitDeps> {
    let mut deps = UnitDeps::default();
    let mut seen: BTreeSet<String> = BTreeSet::new();
    for dir in dirs {
        let Ok(rd) = fs::read_dir(dir) else { continue };
        for ent in rd.flatten() {
            let path = ent.path();
            let name = match path.file_name().and_then(|n| n.to_str()) {
                Some(n)
                    if n.ends_with(".service")
                        || n.ends_with(".socket")
                        || n.ends_with(".mount")
                        || n.ends_with(".timer")
                        || n.ends_with(".target")
                        || n.ends_with(".path")
                        || n.ends_with(".slice")
                        || n.ends_with(".scope")
                        || n.ends_with(".automount") =>
                {
                    n.to_string()
                }
                _ => continue,
            };
            // skip drop-in dirs and aliases ending in @
            if path.is_dir() {
                continue;
            }
            if !seen.insert(name.clone()) {
                continue; // first dir wins (priority order)
            }
            if let Ok(text) = fs::read_to_string(&path) {
                for e in parse_unit_deps(&name, &text) {
                    deps.add(e);
                }
            }
        }
    }
    Ok(deps)
}

/// Normalize install-section edges: a unit's `[Install] WantedBy=X`
/// means X Wants unit — emit as `X -Wants-> unit` when
/// `flip_install` is true.
pub fn normalize_install(deps: &mut UnitDeps) {
    let mut extra = Vec::new();
    for edges in deps.edges.values_mut() {
        let mut kept = Vec::new();
        for e in edges.drain(..) {
            if let Some(inv) = e.kind.inverse() {
                // WantedBy=X in unit U → X Wants U
                extra.push(DepEdge {
                    from: e.to.clone(),
                    to: e.from.clone(),
                    kind: inv,
                    negative: e.negative,
                });
            } else {
                kept.push(e);
            }
        }
        *edges = kept;
    }
    for e in extra {
        deps.add(e);
    }
}

// ================= systemctl backend =================

fn systemctl_bin() -> String {
    std::env::var("SIGMAOS_SYSTEMCTL").unwrap_or_else(|_| "systemctl".into())
}

/// `systemctl show <unit> -p Prop1,Prop2,...` → map of props.
pub fn show_props(unit: &str, props: &[&str]) -> io::Result<BTreeMap<String, String>> {
    let mut out = BTreeMap::new();
    let prop_arg = props.join(",");
    let o = Command::new(systemctl_bin())
        .args(["show", unit, "-p", &prop_arg, "--no-pager"])
        .output()?;
    if !o.status.success() {
        return Err(io::Error::other(format!(
            "systemctl show {unit} failed: {}",
            String::from_utf8_lossy(&o.stderr).trim()
        )));
    }
    for line in String::from_utf8_lossy(&o.stdout).lines() {
        if let Some(eq) = line.find('=') {
            out.insert(line[..eq].to_string(), line[eq + 1..].to_string());
        }
    }
    Ok(out)
}

/// Live dependency edges for one unit via `systemctl show`.
pub fn live_deps(unit: &str) -> io::Result<Vec<DepEdge>> {
    let props = [
        "Requires",
        "Wants",
        "BindsTo",
        "PartOf",
        "Conflicts",
        "After",
        "Before",
        "WantedBy",
        "RequiredBy",
        "Upholds",
    ];
    let map = show_props(unit, &props)?;
    let mut edges = Vec::new();
    for (prop, kind) in [
        ("Requires", DepKind::Requires),
        ("Wants", DepKind::Wants),
        ("BindsTo", DepKind::BindsTo),
        ("PartOf", DepKind::PartOf),
        ("Conflicts", DepKind::Conflicts),
        ("After", DepKind::After),
        ("Before", DepKind::Before),
        ("WantedBy", DepKind::WantedBy),
        ("RequiredBy", DepKind::RequiredBy),
        ("Upholds", DepKind::Upholds),
    ] {
        if let Some(v) = map.get(prop) {
            for tok in v.split_whitespace() {
                let (neg, name) = if let Some(r) = tok.strip_prefix('!') {
                    (true, r)
                } else {
                    (false, tok)
                };
                edges.push(DepEdge {
                    from: unit.to_string(),
                    to: name.to_string(),
                    kind,
                    negative: neg,
                });
            }
        }
    }
    Ok(edges)
}

/// `systemctl list-dependencies [--reverse] [unit]` tree parse.
/// Returns (unit, Vec<(marker, dep_unit)>) — marker is the tree
/// glyph context: ' ' normal, '●' failed/activating.
#[derive(Debug, Clone)]
pub struct TreeNode {
    /// Unit name.
    pub unit: String,
    /// Whether marked with ● (not-found/failed).
    pub marker: bool,
    /// Depth in tree.
    pub depth: usize,
    /// Children.
    pub children: Vec<TreeNode>,
}

/// Parse list-dependencies output into a tree.
pub fn parse_dep_tree(out: &str) -> Option<TreeNode> {
    // Root line: bare unit name; children lines start with spaces +
    // ├─/└─/│ glyphs.
    let mut lines = out.lines().peekable();
    let root_line = lines.next()?.trim().to_string();
    if root_line.is_empty() {
        return None;
    }
    // Build with explicit stack keyed by depth.
    // Depth determined by position of '├'/'└' after whitespace run.
    struct Raw {
        unit: String,
        marker: bool,
        depth: usize,
    }
    let mut raws: Vec<Raw> = vec![Raw {
        unit: root_line,
        marker: false,
        depth: 0,
    }];
    for line in lines {
        let t = line.trim_end();
        if t.trim().is_empty() {
            continue;
        }
        // find the ├ or └ glyph; depth = number of '│'/' ' pairs before it
        let char_pos = t.find(['├', '└']);
        let Some(cp) = char_pos else { continue };
        let prefix = &t[..cp];
        // depth = count of '│ ' or '  ' groups = prefix.chars().count()/2 approx
        let depth = prefix.chars().filter(|c| *c == '│' || *c == ' ').count() / 2 + 1;
        // marker ● may precede the tree glyph (real systemctl puts it
        // before ├/└) or appear after it — check whole line.
        let marker = t.contains('●');
        let after = &t[cp + '├'.len_utf8()..];
        let after = after.trim_start_matches('─').trim();
        let unit = after.trim_start_matches('●').trim().to_string();
        if unit.is_empty() {
            continue;
        }
        raws.push(Raw {
            unit,
            marker,
            depth,
        });
    }
    // assemble tree
    fn build(raws: &[Raw], idx: &mut usize, depth: usize) -> Option<TreeNode> {
        if *idx >= raws.len() || raws[*idx].depth != depth {
            return None;
        }
        let r = &raws[*idx];
        *idx += 1;
        let mut node = TreeNode {
            unit: r.unit.clone(),
            marker: r.marker,
            depth,
            children: Vec::new(),
        };
        while *idx < raws.len() && raws[*idx].depth > depth {
            if let Some(c) = build(raws, idx, raws[*idx].depth) {
                node.children.push(c);
            } else {
                *idx += 1;
            }
        }
        Some(node)
    }
    let mut idx = 0;
    build(&raws, &mut idx, 0)
}

/// Run `systemctl list-dependencies` for a unit.
pub fn live_dep_tree(unit: &str, reverse: bool) -> io::Result<Option<TreeNode>> {
    let mut args = vec!["list-dependencies".to_string(), "--no-pager".to_string()];
    if reverse {
        args.push("--reverse".to_string());
    }
    args.push(unit.to_string());
    let o = Command::new(systemctl_bin()).args(&args).output()?;
    if !o.status.success() {
        return Ok(None);
    }
    Ok(parse_dep_tree(&String::from_utf8_lossy(&o.stdout)))
}

/// BFS collect all units reachable via Requires/Wants/BindsTo
/// (transitive requirement closure) — like `systemctl list-dependencies`
/// but as a flat set.
pub fn requirement_closure(deps: &UnitDeps, root: &str) -> BTreeSet<String> {
    let mut seen = BTreeSet::new();
    let mut q = VecDeque::from([root.to_string()]);
    seen.insert(root.to_string());
    while let Some(u) = q.pop_front() {
        for kind in [
            DepKind::Requires,
            DepKind::Wants,
            DepKind::BindsTo,
            DepKind::PartOf,
        ] {
            for d in deps.deps_of(&u, kind) {
                if seen.insert(d.to_string()) {
                    q.push_back(d.to_string());
                }
            }
        }
    }
    seen
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_unit_requires() {
        let text = "[Unit]\nDescription=x\nRequires=a.service b.service\nWants=!c.service\nAfter=network.target\nConflicts=d.service\n[Service]\nExecStart=/bin/x\n[Install]\nWantedBy=multi-user.target\n";
        let edges = parse_unit_deps("x.service", text);
        assert!(edges
            .iter()
            .any(|e| e.to == "a.service" && e.kind == DepKind::Requires));
        assert!(edges
            .iter()
            .any(|e| e.to == "b.service" && e.kind == DepKind::Requires));
        assert!(edges
            .iter()
            .any(|e| e.to == "c.service" && e.kind == DepKind::Wants && e.negative));
        assert!(edges
            .iter()
            .any(|e| e.to == "network.target" && e.kind == DepKind::After));
        assert!(edges
            .iter()
            .any(|e| e.to == "d.service" && e.kind == DepKind::Conflicts));
        assert!(edges
            .iter()
            .any(|e| e.to == "multi-user.target" && e.kind == DepKind::WantedBy));
        // no Service-section deps
        assert!(!edges.iter().any(|e| e.to.contains("ExecStart")));
    }

    #[test]
    fn normalize_install_flips() {
        let mut d = UnitDeps::default();
        d.add(DepEdge {
            from: "x.service".into(),
            to: "multi-user.target".into(),
            kind: DepKind::WantedBy,
            negative: false,
        });
        normalize_install(&mut d);
        // now multi-user.target Wants x.service
        assert!(d
            .deps_of("multi-user.target", DepKind::Wants)
            .contains(&"x.service"));
        // original WantedBy edge removed
        assert!(d.deps_of("x.service", DepKind::WantedBy).is_empty());
    }

    #[test]
    fn cycle_detection() {
        let mut d = UnitDeps::default();
        for (f, t) in [("a", "b"), ("b", "c"), ("c", "a")] {
            d.add(DepEdge {
                from: format!("{f}.service"),
                to: format!("{t}.service"),
                kind: DepKind::After,
                negative: false,
            });
        }
        let cyc = d.find_order_cycle().unwrap();
        assert!(cyc.len() >= 3);
    }

    #[test]
    fn no_cycle() {
        let mut d = UnitDeps::default();
        d.add(DepEdge {
            from: "a.service".into(),
            to: "b.service".into(),
            kind: DepKind::After,
            negative: false,
        });
        d.add(DepEdge {
            from: "b.service".into(),
            to: "c.service".into(),
            kind: DepKind::After,
            negative: false,
        });
        assert!(d.find_order_cycle().is_none());
    }

    #[test]
    fn parse_dep_tree_real_format() {
        let out = "systemd-journald.service\n\
                   ● ├─-.mount\n\
                   ● ├─system.slice\n\
                   ● ├─systemd-journald-dev-log.socket\n\
                   ● └─systemd-journald.socket\n";
        let t = parse_dep_tree(out).unwrap();
        assert_eq!(t.unit, "systemd-journald.service");
        assert_eq!(t.children.len(), 4);
        assert_eq!(t.children[0].unit, "-.mount");
        assert!(t.children[0].marker);
        assert_eq!(t.children[3].unit, "systemd-journald.socket");
    }

    #[test]
    fn req_closure_works() {
        let mut d = UnitDeps::default();
        d.add(DepEdge {
            from: "a".into(),
            to: "b".into(),
            kind: DepKind::Requires,
            negative: false,
        });
        d.add(DepEdge {
            from: "b".into(),
            to: "c".into(),
            kind: DepKind::Wants,
            negative: false,
        });
        d.add(DepEdge {
            from: "b".into(),
            to: "x".into(),
            kind: DepKind::After,
            negative: false,
        });
        let cl = requirement_closure(&d, "a");
        assert!(cl.contains("a") && cl.contains("b") && cl.contains("c"));
        assert!(!cl.contains("x")); // ordering-only not in closure
    }

    #[test]
    fn dot_export() {
        let mut d = UnitDeps::default();
        d.add(DepEdge {
            from: "a".into(),
            to: "b".into(),
            kind: DepKind::Requires,
            negative: false,
        });
        let dot = d.to_dot();
        assert!(dot.contains("digraph"));
        assert!(dot.contains("\"a\" -> \"b\""));
    }

    #[test]
    fn live_systemctl_show() {
        // real systemctl if available
        if Command::new("systemctl").arg("--version").output().is_err() {
            return;
        }
        let deps = live_deps("systemd-journald.service").unwrap();
        assert!(!deps.is_empty());
        assert!(deps.iter().any(|e| e.kind == DepKind::Requires));
    }
}
