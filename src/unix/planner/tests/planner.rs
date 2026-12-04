// SPDX-License-Identifier: LGPL-2.1-or-later
//! Planner tests on small synthetic frames, plus the HZD frames when `M4DX_IR_DIR` points at a directory of `.ir` files
//! (made with tools/planner/export_ir.py; the captures stay out of git).

use m4dx_planner::plan::{EncoderType, LoadAction};
use m4dx_planner::{M2_PRO, parse, plan_frame, summarize};

/// 1920x1200 RGBA16F colour target 1, D32 depth 2, a 2048² shadow map 3, a UAV buffer 4, a sampled texture 5.
const RES: &str = "\
R 1 1920 1200 1 1 8 TEXTURE2D RGBA16F
R 2 1920 1200 1 1 4 TEXTURE2D D32_FLOAT
R 3 2048 2048 1 1 4 TEXTURE2D D32_FLOAT
R 4 65536 1 1 1 1 BUFFER UNKNOWN
R 5 1920 1200 1 1 8 TEXTURE2D RGBA16F
";

fn frame(body: &str) -> m4dx_planner::Frame {
    parse(&format!(
        "# M4DX planner IR v1, scene test, from test\n{RES}{body}"
    ))
    .expect("parse")
}

#[test]
fn clear_folds_into_the_next_pass_and_passes_on_the_same_targets_merge() {
    // clear RT, clear depth, two G-buffer-like passes on the same targets (the second loads/tests them)
    let f = frame(
        "N 1 clear_rt 1 0 L0 0\nA 1 w 1 clear_rt none -1 -1\n\
         N 2 clear_ds 1 0 L0 0\nA 2 w 2 clear_ds none -1 -1\n\
         N 3 render 1 0 L0 10\nA 3 w 1 rtv om 0 0\nA 3 w 2 dsv om 0 0\nA 3 r 5 srv ps -1 -1\n\
         N 4 render 1 0 L1 20\nA 4 r 1 rtv_load om 0 0\nA 4 w 1 rtv om 0 0\nA 4 r 2 dsv_test om 0 0\nA 4 w 2 dsv om 0 0\n",
    );
    let c = plan_frame(&f);
    assert_eq!(c.straight.encoders.len(), 4);
    assert_eq!(c.planned.encoders.len(), 1, "{:#?}", c.planned.encoders);
    let e = &c.planned.encoders[0];
    assert_eq!(e.ty, EncoderType::Render);
    assert_eq!(e.draws, 30);
    assert!(e.attachments.iter().all(|a| a.load == LoadAction::Clear));
    assert!(c.planned.violations.is_empty() && c.straight.violations.is_empty());
}

#[test]
fn fragment_output_read_through_memory_splits_the_pass() {
    // pass 2 samples what pass 1 rendered into target 5 while both write target 1: must not share an encoder
    let f = frame(
        "N 1 render 1 0 L0 1\nA 1 w 1 rtv om 0 0\nA 1 w 5 uav ps -1 -1\n\
         N 2 render 1 0 L0 1\nA 2 w 1 rtv om 0 0\nA 2 r 5 srv ps -1 -1\n",
    );
    let c = plan_frame(&f);
    assert_eq!(c.planned.encoders.len(), 2);
    assert_eq!(
        c.planned.encoders[1].waits,
        vec![(0, m4dx_planner::ir::Stage::Fragment)]
    );
    assert!(c.planned.violations.is_empty());
}

#[test]
fn vertex_to_vertex_dependency_merges_with_a_barrier() {
    let f = frame(
        "N 1 render 1 0 L0 1\nA 1 w 3 dsv om 0 0\nA 1 w 4 uav vs -1 -1\n\
         N 2 render 1 0 L0 1\nA 2 w 3 dsv om 0 0\nA 2 r 4 srv vs -1 -1\n",
    );
    let c = plan_frame(&f);
    assert_eq!(c.planned.encoders.len(), 1);
    assert_eq!(c.planned.encoders[0].vertex_barriers, 1);
}

#[test]
fn dispatches_share_one_compute_encoder_with_barriers_only_where_needed() {
    let f = frame(
        "N 1 dispatch 1 0 L0 0\nA 1 w 4 uav cs -1 -1\n\
         N 2 dispatch 1 0 L0 0\nA 2 r 5 srv cs -1 -1\n\
         N 3 dispatch 1 0 L0 0\nA 3 r 4 uav_read cs -1 -1\n",
    );
    let c = plan_frame(&f);
    assert_eq!(c.planned.encoders.len(), 1);
    assert_eq!(c.planned.encoders[0].compute_barriers, 1);
    assert_eq!(c.straight.encoders.len(), 3);
}

#[test]
fn store_is_dont_care_when_the_next_frame_clears_first() {
    // the frame starts by clearing the depth buffer, so the last pass using it need not store it
    let f = frame(
        "N 1 clear_ds 1 0 L0 0\nA 1 w 2 clear_ds none -1 -1\n\
         N 2 render 1 0 L0 5\nA 2 w 2 dsv om 0 0\nA 2 w 1 rtv om 0 0\n\
         N 3 render 1 0 L0 1\nA 3 r 1 srv ps -1 -1\nA 3 w 5 rtv om 0 0\n",
    );
    let c = plan_frame(&f);
    let pass = &c.planned.encoders[0];
    let depth = pass.attachments.iter().find(|a| a.depth).unwrap();
    assert_eq!(depth.load, LoadAction::Clear);
    assert!(
        !depth.store,
        "depth is cleared at the start of the next frame"
    );
    let colour = pass.attachments.iter().find(|a| !a.depth).unwrap();
    assert!(colour.store, "colour is sampled by pass 3");
}

#[test]
fn signal_boundaries_are_never_crossed() {
    let f = frame(
        "N 1 render 1 0 L0 1\nA 1 w 1 rtv om 0 0\nS signal 1 7\n\
         N 2 render 1 1 L1 1\nA 2 w 1 rtv om 0 0\n",
    );
    assert_eq!(plan_frame(&f).planned.encoders.len(), 2);
}

#[test]
fn reorder_joins_a_pass_with_its_earlier_twin() {
    // A(shadow) B(colour, independent) C(shadow again): C moves next to A and merges with it
    let f = frame(
        "N 1 render 1 0 L0 1\nA 1 w 3 dsv om 0 0\n\
         N 2 render 1 0 L0 1\nA 2 w 1 rtv om 0 0\n\
         N 3 render 1 0 L0 1\nA 3 w 3 dsv om 0 0\n",
    );
    let c = plan_frame(&f);
    assert_eq!(c.moves, 1);
    assert_eq!(c.planned.encoders.len(), 3);
    assert_eq!(c.reordered.encoders.len(), 2);
    assert!(c.reordered.violations.is_empty());
}

#[test]
fn reorder_does_not_pass_a_producer() {
    // C samples what B rendered: it may not move before B
    let f = frame(
        "N 1 render 1 0 L0 1\nA 1 w 3 dsv om 0 0\n\
         N 2 render 1 0 L0 1\nA 2 w 1 rtv om 0 0\n\
         N 3 render 1 0 L0 1\nA 3 w 3 dsv om 0 0\nA 3 r 1 srv ps -1 -1\n",
    );
    assert_eq!(plan_frame(&f).moves, 0);
}

#[test]
fn hzd_frames_when_available() {
    let Ok(dir) = std::env::var("M4DX_IR_DIR") else {
        eprintln!("M4DX_IR_DIR not set: skipping the HZD frames");
        return;
    };
    let mut n = 0;
    for entry in std::fs::read_dir(&dir).expect("M4DX_IR_DIR") {
        let path = entry.unwrap().path();
        if path.extension().and_then(|e| e.to_str()) != Some("ir") {
            continue;
        }
        let f = parse(&std::fs::read_to_string(&path).unwrap()).unwrap();
        let c = plan_frame(&f);
        let (s0, s1, s2) = (
            summarize(&c.straight, &M2_PRO),
            summarize(&c.planned, &M2_PRO),
            summarize(&c.reordered, &M2_PRO),
        );
        eprintln!(
            "{}: encoders {} / {} / {}, est µs {:.0} / {:.0} / {:.0}",
            f.scene,
            s0.encoders(),
            s1.encoders(),
            s2.encoders(),
            s0.total_us,
            s1.total_us,
            s2.total_us
        );
        assert!(
            c.planned.violations.is_empty(),
            "{}: {:?}",
            f.scene,
            &c.planned.violations[..3.min(c.planned.violations.len())]
        );
        assert!(
            c.reordered.violations.is_empty(),
            "{}: {:?}",
            f.scene,
            &c.reordered.violations[..3.min(c.reordered.violations.len())]
        );
        assert!(s2.encoders() <= s1.encoders() && s1.encoders() < s0.encoders());
        assert!(s2.total_us < s0.total_us);
        n += 1;
    }
    assert!(n > 0, "no .ir files in {dir}");
}

#[test]
fn own_pixel_pass_fuses_through_tile_memory() {
    // pass 1 renders target 1; pass 2 (one full-screen draw) reads it only at its own pixel and writes target 5
    let body = "N 1 render 1 0 L0 10\nA 1 w 1 rtv om 0 0\n\
                N 2 render 1 0 L0 1\nA 2 r 1 srv ps -1 -1\nA 2 w 5 rtv om 0 0\n\
                N 3 render 1 0 L0 1\nA 3 r 5 srv ps -1 -1\nA 3 w 1 rtv om 0 0\n";
    let c = plan_frame(&frame(body));
    assert_eq!(c.fused.encoders.len(), 3, "no F line: no fusion");
    let c = plan_frame(&frame(&format!("{body}F 2 1\n")));
    assert_eq!(c.fused.encoders.len(), 2);
    assert_eq!(c.fused.encoders[0].fused, 1);
    assert_eq!(c.fused.encoders[0].attachments.len(), 2);
    assert!(c.fused.violations.is_empty());
    // a neighbourhood read (no F line for node 3) still splits
    assert_eq!(c.fused.encoders[1].nodes, vec![2]);
}
