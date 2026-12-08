#![forbid(unsafe_code)]
//! SigmaOS-systemd-dependency-graph — systemd dependency graph CLI.
//!
//! Commands:
//!   deps <unit> [--live|--static]   list dependencies of a unit
//!   tree <unit> [--reverse]         list-dependencies tree
//!   reverse <unit>                  units that depend on <unit>
//!   closure <unit>                  transitive Requires/Wants/BindsTo/PartOf
//!   cycle [--dirs D...]             detect After= ordering cycles
//!   dot [--dirs D...]               Graphviz DOT export
//!   scan [dirs...]                  parse unit files → dep graph
//!
//! --live (default for deps/tree): query systemctl.
//! --static/--dirs: parse unit files from dirs (default system dirs).
//!
//! Env: SIGMAOS_SYSTEMCTL, SIGMAOS_UNIT_DIRS (colon-separated).

use std::path::PathBuf;
use std::process::ExitCode;

use systemd_dependency_graph::{
    graph_from_unit_dirs, live_dep_tree, live_deps, normalize_install, requirement_closure,
    DepKind,
};

fn fail(msg: impl std::fmt::Display) -> ExitCode {
    eprintln!("sigmaos-systemd-depgraph: {msg}");
    ExitCode::from(1)
}

fn usage() -> ExitCode {
    eprintln!("usage: sigmaos-systemd-depgraph <deps|tree|reverse|closure|cycle|dot|scan> ...");
    ExitCode::from(2)
}

fn default_dirs() -> Vec<PathBuf> {
    if let Ok(dirs) = std::env::var("SIGMAOS_UNIT_DIRS") {
        return dirs.split(':').map(PathBuf::from).collect();
    }
    vec![
        PathBuf::from("/etc/systemd/system"),
        PathBuf::from("/run/systemd/system"),
        PathBuf::from("/usr/lib/systemd/system"),
        PathBuf::from("/lib/systemd/system"),
    ]
}

fn unit_dirs_arg(args: &[String], start: usize) -> Vec<PathBuf> {
    args[start..]
        .iter()
        .filter(|a| !a.starts_with("--"))
        .map(PathBuf::from)
        .collect()
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let Some(cmd) = args.first() else {
        return usage();
    };
    let live = !args.iter().any(|a| a == "--static");
    match cmd.as_str() {
        "deps" => {
            let Some(unit) = args.get(1) else {
                return usage();
            };
            if live {
                match live_deps(unit) {
                    Ok(edges) => {
                        for e in edges {
                            println!(
                                "{:<10} {} {}",
                                e.kind.directive(),
                                if e.negative { "!" } else { "" },
                                e.to
                            );
                        }
                        ExitCode::SUCCESS
                    }
                    Err(e) => fail(e),
                }
            } else {
                let dirs = unit_dirs_arg(&args, 2);
                let dirs = if dirs.is_empty() {
                    default_dirs()
                } else {
                    dirs
                };
                match graph_from_unit_dirs(&dirs).map(|mut d| {
                    normalize_install(&mut d);
                    d
                }) {
                    Ok(d) => {
                        let mut found = false;
                        for kind in [
                            DepKind::Requires,
                            DepKind::Wants,
                            DepKind::BindsTo,
                            DepKind::PartOf,
                            DepKind::Conflicts,
                            DepKind::After,
                            DepKind::Before,
                        ] {
                            for dep in d.deps_of(unit, kind) {
                                println!("{:<10} {dep}", kind.directive());
                                found = true;
                            }
                        }
                        if !found {
                            println!("(no deps)");
                        }
                        ExitCode::SUCCESS
                    }
                    Err(e) => fail(e),
                }
            }
        }
        "tree" => {
            let Some(unit) = args.get(1) else {
                return usage();
            };
            let reverse = args.iter().any(|a| a == "--reverse");
            if live {
                match live_dep_tree(unit, reverse) {
                    Ok(Some(t)) => {
                        print_tree(&t, 0);
                        ExitCode::SUCCESS
                    }
                    Ok(None) => fail(format!("no such unit or systemctl failed: {unit}")),
                    Err(e) => fail(e),
                }
            } else {
                fail("tree requires --live (systemctl)")
            }
        }
        "reverse" | "closure" => {
            let Some(unit) = args.get(1) else {
                return usage();
            };
            let dirs = unit_dirs_arg(&args, 2);
            let dirs = if dirs.is_empty() {
                default_dirs()
            } else {
                dirs
            };
            match graph_from_unit_dirs(&dirs).map(|mut d| {
                normalize_install(&mut d);
                d
            }) {
                Ok(d) => {
                    if cmd == "reverse" {
                        for (from, kind) in d.rdeps_of(unit) {
                            println!("{:<10} {from}", kind.directive());
                        }
                    } else {
                        for u in requirement_closure(&d, unit) {
                            println!("{u}");
                        }
                    }
                    ExitCode::SUCCESS
                }
                Err(e) => fail(e),
            }
        }
        "cycle" => {
            let dirs = unit_dirs_arg(&args, 1);
            let dirs = if dirs.is_empty() {
                default_dirs()
            } else {
                dirs
            };
            match graph_from_unit_dirs(&dirs).map(|mut d| {
                normalize_install(&mut d);
                d
            }) {
                Ok(d) => match d.find_order_cycle() {
                    Some(cyc) => {
                        println!("ordering cycle: {}", cyc.join(" -> "));
                        ExitCode::from(1)
                    }
                    None => {
                        println!("no ordering cycle");
                        ExitCode::SUCCESS
                    }
                },
                Err(e) => fail(e),
            }
        }
        "dot" => {
            let dirs = unit_dirs_arg(&args, 1);
            let dirs = if dirs.is_empty() {
                default_dirs()
            } else {
                dirs
            };
            match graph_from_unit_dirs(&dirs).map(|mut d| {
                normalize_install(&mut d);
                d
            }) {
                Ok(d) => {
                    print!("{}", d.to_dot());
                    ExitCode::SUCCESS
                }
                Err(e) => fail(e),
            }
        }
        "scan" => {
            let dirs = unit_dirs_arg(&args, 1);
            let dirs = if dirs.is_empty() {
                default_dirs()
            } else {
                dirs
            };
            match graph_from_unit_dirs(&dirs) {
                Ok(d) => {
                    let units = d.units().len();
                    let edges: usize = d.edges.values().map(Vec::len).sum();
                    println!("units: {units}, edges: {edges}");
                    for (u, es) in &d.edges {
                        println!("{u}: {} deps", es.len());
                    }
                    ExitCode::SUCCESS
                }
                Err(e) => fail(e),
            }
        }
        _ => usage(),
    }
}

fn print_tree(t: &systemd_dependency_graph::TreeNode, indent: usize) {
    let marker = if t.marker { "● " } else { "" };
    println!("{}{}{}", "  ".repeat(indent), marker, t.unit);
    for c in &t.children {
        print_tree(c, indent + 1);
    }
}
