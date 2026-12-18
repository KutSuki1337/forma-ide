use super::*;
use crate::{
    folding::{FoldMap, FoldState, Revision},
    lexical::Language,
};
use forma_text::Document;
use serde_json::json;

fn now_key(generation: u64) -> Key {
    Key {
        tab: 1,
        generation,
        fold_projection: 0,
    }
}

fn input(doc: &Document) -> Option<(LineLengths, Plan)> {
    Some((doc.line_lengths(), Plan::new(doc.line_count(), Some)?))
}

#[test]
fn layout_keeps_narrow_and_lower_pane_geometry_and_rescales_hits() {
    let wide = Layout::new(1180., 740., true, 600).with_tasks(true);
    let enabled = wide.with_minimap(true);
    assert_eq!(enabled.tab, wide.tab);
    assert_eq!(enabled.tasks, wide.tasks);
    assert_eq!(enabled.editor.right(), enabled.minimap.x);
    assert!(!enabled.editor.intersects(enabled.minimap));
    assert!(!enabled.tasks.intersects(enabled.minimap));
    let n = Layout::new(720., 740., true, 600).with_minimap(true);
    assert!(n.minimap.w > 0.); // at this width the Explorer has collapsed
    assert_eq!(
        Layout::new(545., 740., true, 600)
            .with_minimap(true)
            .minimap
            .w,
        0.
    );
    assert_eq!(
        Layout::new(1180., 200., true, 600)
            .with_tasks(true)
            .with_minimap(true)
            .minimap
            .w,
        0.
    );
    for scale in [0.75, 1., 1.5, 2., 3.] {
        let v = Viewport::new(enabled, 1., 600, 240);
        let bounds = v.track.scaled(scale);
        let point = (bounds.x + bounds.w / 2., bounds.y + bounds.h / 2.);
        assert!(v.track.contains(point.0 / scale, point.1 / scale));
        let (lo, hi) = (v.track.y, v.track.bottom() - 0.01);
        assert_eq!(v.click(lo), 0);
        assert_eq!(v.click(hi), v.max_top);
        assert!(v.click(point.1 / scale).abs_diff(v.max_top / 2) <= 1);
        assert_eq!(v.click(v.thumb.y + v.thumb.h / 2.), 240);
        let short = Viewport::new(enabled, 1., 3, 0);
        assert_eq!(short.max_top, 0);
        assert_eq!(short.thumb.h, short.track.h);
        assert_eq!(short.click(short.track.bottom()), 0);
    }
}

#[test]
fn only_numeric_clipped_density_no_full_line_or_large_source_scan() {
    let doc = Document::from_bytes("é\r\n漢🙂\r\n\r\n".as_bytes()).unwrap();
    let (lengths, plan) = input(&doc).unwrap();
    let d = plan.sample(lengths, &AtomicBool::new(false)).unwrap();
    assert_eq!(
        d.bands(4).collect::<Vec<_>>(),
        [(0, 1, 1), (1, 2, 2), (2, 3, 0), (3, 4, 0)]
    );
    assert_eq!(d.bands(3).count(), 0);
    let doc = Document::from_bytes(&[b'x'; 65_537]).unwrap();
    let (lengths, plan) = input(&doc).unwrap();
    assert_eq!(
        plan.sample(lengths, &AtomicBool::new(false))
            .unwrap()
            .levels,
        [LEVELS]
    );
    assert!(eligible(MAX_BYTES, MAX_ROWS));
    assert!(!eligible(MAX_BYTES + 1, MAX_ROWS));
    assert!(!eligible(20, MAX_ROWS + 1));
    assert!(!eligible(0, 0));
    assert!(Plan::new(MAX_ROWS + 1, |_| panic!("oversized projection queried")).is_none());
    assert!(Plan::new(1, |_| Some(MAX_ROWS)).is_none());
    let mut lookups = 0;
    let draft = Plan::new(MAX_ROWS, |row| {
        lookups += 1;
        Some(row)
    })
    .unwrap();
    assert_eq!(lookups, BINS * ROWS_PER_BIN);
    assert!(draft.buckets.first().unwrap()[0] < 128);
    assert!(u64::from(draft.buckets.last().unwrap()[3]) > MAX_ROWS - 128);
    let empty = Document::untitled();
    assert!(draft
        .sample(empty.line_lengths(), &AtomicBool::new(true))
        .is_none());
}

#[test]
fn equal_size_folds_different_positions_produce_different_maps() {
    let src = format!("{{\n{}\n}}\n{{\nx\n}}\nend", "b".repeat(128));
    let doc = Document::from_bytes(src.as_bytes()).unwrap();
    let b = |token: &str| u32::try_from(src.find(token).unwrap()).unwrap();
    let raw = serde_json::to_vec(&json!({"schema_version":1,"language":"rust",
    "coordinate_system":"normalized-utf8-bytes;half-open;one-based-inclusive-lines",
    "source_bytes":src.len(),"complete":true,"complete_until":src.len(), "diagnostics":[],
    "ranges":[
        {"start_byte":0,"end_byte":b("}\n{")+1,"start_line":1,"end_line":3,"kind":"block"},
        {"start_byte":b("{\nx"),"end_byte":b("}\nend")+1,"start_line":4,"end_line":6,"kind":"block"}
    ]}))
    .unwrap();
    let rev = Revision {
        tab: 1,
        generation: 1,
        language: Some(Language::Rust),
        source_bytes: doc.len_bytes(),
        source_rows: doc.line_count(),
    };
    let mut folds = FoldState::default();
    let t = folds.begin(rev).unwrap();
    assert!(folds.apply(
        t,
        rev,
        Some(FoldMap::parse_json(Language::Rust, &src, &raw).unwrap())
    ));
    let sample = |state: &FoldState| {
        let view = state.view(rev);
        Plan::new(view.visible_rows(), |x| view.source_row(x))
            .unwrap()
            .sample(doc.line_lengths(), &AtomicBool::new(false))
            .unwrap()
    };
    assert_eq!(folds.toggle_source(rev, 0), Some(true));
    let a = sample(&folds);
    let first = folds.projection_epoch();
    assert_eq!(a.levels.iter().max(), Some(&1));
    assert_eq!(folds.toggle_source(rev, 0), Some(false));
    assert_eq!(folds.toggle_source(rev, 3), Some(true));
    let b = sample(&folds);
    assert_ne!(first, folds.projection_epoch());
    assert_eq!(a.display_rows, b.display_rows);
    assert_eq!(b.levels.iter().max(), Some(&LEVELS));
}

#[test]
fn real_worker_rejects_old_tab_same_generation_and_already_completed_off_on_result() {
    let (tx, rx) = mpsc::channel();
    let mut hub = Hub::new(move |r| {
        let _ = tx.send(r);
    });
    let now = Instant::now();
    assert!(!hub.launch_due(now, || panic!("off mode tried to collect input")));
    assert!(hub.tx.is_none());
    let a = now_key(1);
    hub.observe(now, Some(a));
    assert!(!hub.launch_due(now, || panic!("debounce was bypassed")));
    let due = now + DEBOUNCE;
    let doc = Document::from_bytes(b"alpha\n\nbeta").unwrap();
    assert!(!hub.launch_due(due, || input(&doc)));
    let reply = rx.recv_timeout(Duration::from_secs(2)).unwrap();
    assert!(matches!(hub.paint(Some(a)), Paint::Pending));
    let b = Key { tab: 2, ..a };
    hub.observe(due, Some(b));
    hub.observe(due, None);
    hub.observe(due, Some(a));
    let next = due + DEBOUNCE;
    assert!(!hub.launch_due(next, || panic!("superseded request still outstanding")));
    assert!(!hub.accept(Some(a), reply));
    assert!(!hub.launch_due(next, || input(&doc)));
    let reply = rx.recv_timeout(Duration::from_secs(2)).unwrap();
    assert!(hub.accept(Some(a), reply));
    assert!(matches!(hub.paint(Some(a)), Paint::Density(_)));
    assert!(matches!(hub.paint(Some(b)), Paint::Pending));
}

#[test]
fn late_edited_revision_rejected_even_before_reconciliation() {
    let (tx, rx) = mpsc::channel();
    let mut hub = Hub::new(move |r| {
        let _ = tx.send(r);
    });
    let now = Instant::now();
    let a = now_key(9);
    let b = now_key(10);
    let mut doc = Document::from_bytes(b"\nabc\n").unwrap();
    hub.observe(now, Some(a));
    let due = now + DEBOUNCE;
    assert!(!hub.launch_due(due, || input(&doc)));
    let stale = rx.recv_timeout(Duration::from_secs(2)).unwrap();
    doc.replace(0..5, "abcd\n").unwrap();
    assert!(!hub.accept(Some(b), stale));
    assert!(matches!(hub.paint(Some(b)), Paint::Pending));
    hub.observe(due, Some(b));
    assert!(!hub.launch_due(due + DEBOUNCE, || input(&doc)));
    let fresh = rx.recv_timeout(Duration::from_secs(2)).unwrap();
    assert!(hub.accept(Some(b), fresh));
    let Paint::Density(d) = hub.paint(Some(b)) else {
        panic!("no updated density")
    };
    assert_eq!(d.levels, [1, 0]);
}

#[test]
#[ignore = "manual release timing of maximum-size synthetic work"]
fn perf_minimap_plan_and_sampling() {
    let mut source = "x".repeat(31);
    source.push('\n');
    let mut source = source.repeat(65_535);
    source.push_str(&"x".repeat(32));
    let doc = Document::from_bytes(source.as_bytes()).unwrap();
    assert_eq!((doc.len_bytes(), doc.line_count()), (MAX_BYTES, MAX_ROWS));
    // Represent a dense set of independent collapsed intervals. This exercises
    // both bounded sampling and the display→source binary-search cost.
    let boundaries: Vec<_> = (0..4096).map(|i| (8 * i + 1, i + 1)).collect();
    let lookup = |row| {
        let at = boundaries.partition_point(|(n, _)| *n <= row);
        Some(row + boundaries[..at].last().map_or(0, |(_, hidden)| *hidden))
    };
    let mut plans = Vec::new();
    let mut samples = Vec::new();
    for _ in 0..110 {
        let start = Instant::now();
        let plan = Plan::new(MAX_ROWS - 4096, lookup).unwrap();
        let snapshot = doc.line_lengths();
        plans.push(start.elapsed().as_nanos());
        let start = Instant::now();
        std::hint::black_box(plan.sample(snapshot, &AtomicBool::new(false)).unwrap());
        samples.push(start.elapsed().as_nanos());
    }
    let (tx, rx) = mpsc::channel();
    let mut hub = Hub::new(move |r| {
        let _ = tx.send(r);
    });
    let mut enqueues = Vec::new();
    for generation in 0..110 {
        let now = Instant::now();
        let key = Some(now_key(generation));
        hub.observe(now, key);
        let start = Instant::now();
        assert!(!hub.launch_due(now + DEBOUNCE, || {
            Some((doc.line_lengths(), Plan::new(MAX_ROWS - 4096, lookup)?))
        }));
        enqueues.push(start.elapsed().as_nanos());
        assert!(hub.accept(key, rx.recv_timeout(Duration::from_secs(2)).unwrap()));
    }
    let percentile = |series: &mut [u128]| {
        series.sort_unstable();
        ((series[49] + series[50]) / 2, series[94])
    };
    println!(
        "synthetic minimap n=100 (median,p95) ns: plan={:?} enqueue={:?} sample={:?}",
        percentile(&mut plans[10..]),
        percentile(&mut enqueues[10..]),
        percentile(&mut samples[10..])
    );
}
