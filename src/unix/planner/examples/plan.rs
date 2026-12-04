// SPDX-License-Identifier: LGPL-3.0-or-later
//! cargo run --release --example plan -- frame.ir [m2pro|m5max]
//! Prints the straight / planned / reordered comparison of planner/README.md for one frame.

use m4dx_planner::{M2_PRO, M5_MAX, parse, plan_frame, summarize};

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let Some(path) = args.get(1) else {
        eprintln!("usage: plan frame.ir [m2pro|m5max]");
        std::process::exit(2);
    };
    let model = if args.get(2).map(String::as_str) == Some("m5max") {
        M5_MAX
    } else {
        M2_PRO
    };
    let text = std::fs::read_to_string(path).unwrap_or_else(|e| panic!("{path}: {e}"));
    let f = parse(&text).unwrap_or_else(|e| panic!("{path}: {e}"));
    let c = plan_frame(&f);
    println!(
        "scene {}: {} nodes, {} queue ops, {} edges, {} reorder moves, model {}",
        f.scene,
        f.nodes.len(),
        f.queue_ops,
        c.edges.len(),
        c.moves,
        model.name
    );
    println!(
        "{:<9} {:>8} {:>6} {:>6} {:>5} {:>5} {:>6} {:>8} {:>7} {:>7} {:>7} {:>8} {:>4}",
        "mode",
        "encoders",
        "render",
        "waits",
        "V>V",
        "csb",
        "loads",
        "tile MB",
        "fixed",
        "tile",
        "sync",
        "est us",
        "viol"
    );
    for (name, p) in [
        ("straight", &c.straight),
        ("plan", &c.planned),
        ("reorder", &c.reordered),
        ("fused", &c.fused),
    ] {
        let s = summarize(p, &model);
        println!(
            "{:<9} {:>8} {:>6} {:>6} {:>5} {:>5} {:>6} {:>8.0} {:>7.0} {:>7.0} {:>7.0} {:>8.0} {:>4}",
            name,
            s.encoders(),
            s.render,
            s.waits,
            s.vertex_barriers,
            s.compute_barriers,
            s.loads,
            s.tile_mb,
            s.fixed_us,
            s.tile_us,
            s.sync_us,
            s.total_us,
            s.violations
        );
        for v in p.violations.iter().take(5) {
            println!("  violation: {v}");
        }
    }
}
