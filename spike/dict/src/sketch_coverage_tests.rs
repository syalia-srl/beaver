//! The coverage suite for the sketch value and its header. Separate from the
//! module because the gate refuses inline `#[cfg(test)]` blocks in the
//! instrumented sources.

use crate::sketch::{Sketch, SketchOptions};
use crate::sketch_format::{
    ENCODING_JSON, HEADER_BYTES, bloom_params, bloom_rate, decode, hll_precision,
};

fn add_range(sketch: &mut Sketch, prefix: &str, from: usize, to: usize) {
    for n in from..to {
        sketch.add(format!("{prefix}-{n}").as_bytes());
    }
}

fn contained(sketch: &Sketch, prefix: &str, from: usize, to: usize) -> bool {
    (from..to).all(|n| sketch.contains(format!("{prefix}-{n}").as_bytes()).unwrap())
}

#[test]
fn default_shape_is_the_documented_size() {
    let sketch = Sketch::new(SketchOptions::default()).unwrap();
    let bytes = sketch.to_bytes();
    assert_eq!(bytes.len(), 1_214_581);
    let decoded = decode(&bytes).unwrap();
    assert_eq!(decoded.shape.bits, 9_585_059);
    assert_eq!(decoded.shape.k, 7);
    assert_eq!(decoded.shape.m, 16_384);
    assert_eq!(decoded.shape.precision(), 14);
    assert_eq!(decoded.shape.capacity, 1_000_000);
    assert!(decoded.shape.has_filter() && decoded.shape.has_registers());
}

#[test]
fn a_full_filter_never_misses_and_lies_about_one_in_a_hundred() {
    let mut sketch = Sketch::new(SketchOptions::membership_only(100_000, 0.01)).unwrap();
    add_range(&mut sketch, "item", 0, 100_000);

    assert!(contained(&sketch, "item", 0, 100_000), "a false negative");

    let probes = 10_000;
    let lies = (0..probes)
        .filter(|n| sketch.contains(format!("absent-{n}").as_bytes()).unwrap())
        .count();
    assert!(
        lies < probes / 40,
        "{lies} false positives in {probes}, above 2.5%"
    );
    assert!(lies > 0, "a full filter that claims no false positive is broken");
}

#[test]
fn the_count_lands_within_its_dial() {
    let mut sketch = Sketch::new(SketchOptions::count_only(0.01)).unwrap();
    add_range(&mut sketch, "user", 0, 100_000);
    let estimate = sketch.count().unwrap() as f64;
    let error = (estimate - 100_000.0).abs() / 100_000.0;
    assert!(error < 0.03, "estimate {estimate} is {error:.3} off");
}

#[test]
fn a_small_count_uses_linear_counting() {
    let mut sketch = Sketch::new(SketchOptions::count_only(0.01)).unwrap();
    add_range(&mut sketch, "few", 0, 100);
    let estimate = sketch.count().unwrap() as i64;
    assert!((estimate - 100).abs() <= 10, "estimate {estimate} for 100");
}

#[test]
fn merging_two_halves_is_the_whole() {
    let mut left = Sketch::new(SketchOptions::default()).unwrap();
    let mut right = Sketch::new(SketchOptions::default()).unwrap();
    add_range(&mut left, "half", 0, 60_000);
    add_range(&mut right, "half", 60_000, 120_000);

    left.merge(&right).unwrap();
    let estimate = left.count().unwrap() as f64;
    assert!(
        (estimate - 120_000.0).abs() / 120_000.0 < 0.03,
        "merged estimate {estimate}"
    );
    assert!(
        contained(&left, "half", 0, 120_000),
        "an item from one half went missing"
    );
}

#[test]
fn merging_is_refused_across_shapes_and_encodings() {
    let mut small = Sketch::new(SketchOptions::membership_only(10_000, 0.01)).unwrap();
    let large = Sketch::new(SketchOptions::membership_only(20_000, 0.01)).unwrap();
    let error = small.merge(&large).unwrap_err().to_string();
    assert!(error.contains("different shapes"), "{error}");

    let json = Sketch::new(SketchOptions::default().json()).unwrap();
    let raw = Sketch::new(SketchOptions::default()).unwrap();
    let mut raw = raw;
    let error = raw.merge(&json).unwrap_err().to_string();
    assert!(error.contains("different shapes"), "{error}");
    assert_eq!(json.encoding(), ENCODING_JSON);
}

#[test]
fn the_header_refuses_what_does_not_parse() {
    let good = Sketch::new(SketchOptions::default()).unwrap().to_bytes();

    assert!(Sketch::from_bytes(&good[..HEADER_BYTES - 1]).is_err());

    let mut bad = good.clone();
    bad[0] = b'X';
    let error = Sketch::from_bytes(&bad).unwrap_err().to_string();
    assert!(error.contains("BVSK"), "{error}");
    assert!(error.contains("3.0 upgrade"), "{error}");

    let mut bad = good.clone();
    bad[4] = 9;
    assert!(Sketch::from_bytes(&bad)
        .unwrap_err()
        .to_string()
        .contains("version 9"));

    let mut bad = good.clone();
    bad[5] = 9;
    assert!(Sketch::from_bytes(&bad)
        .unwrap_err()
        .to_string()
        .contains("kind 9"));

    let mut bad = good.clone();
    bad[6] = 0x40;
    assert!(Sketch::from_bytes(&bad)
        .unwrap_err()
        .to_string()
        .contains("flags"));

    let mut bad = good.clone();
    bad[7] = 0;
    assert!(Sketch::from_bytes(&bad)
        .unwrap_err()
        .to_string()
        .contains("hash 0"));

    let mut bad = good.clone();
    bad[9] = 1;
    assert!(Sketch::from_bytes(&bad)
        .unwrap_err()
        .to_string()
        .contains("reserved"));

    let mut bad = good.clone();
    bad[28] = 0;
    assert!(Sketch::from_bytes(&bad)
        .unwrap_err()
        .to_string()
        .contains("k is 0"));

    let mut bad = good.clone();
    bad.push(0);
    assert!(Sketch::from_bytes(&bad)
        .unwrap_err()
        .to_string()
        .contains("header and shape call for"));
}

#[test]
fn the_bytes_do_not_depend_on_the_order_items_arrived() {
    let mut one = Sketch::new(SketchOptions::default()).unwrap();
    let mut other = Sketch::new(SketchOptions::default()).unwrap();
    for n in 0..2_000 {
        one.add(format!("item-{n}").as_bytes());
    }
    for n in (0..2_000).rev() {
        other.add(format!("item-{n}").as_bytes());
    }
    assert_eq!(one.to_bytes(), other.to_bytes());
    assert_eq!(
        Sketch::from_bytes(&one.to_bytes()).unwrap().count().unwrap(),
        one.count().unwrap()
    );
}

#[test]
fn a_sketch_can_carry_one_part_and_refuses_the_other_question() {
    let mut counter = Sketch::new(SketchOptions::count_only(0.01)).unwrap();
    let bytes = counter.to_bytes();
    assert_eq!(bytes.len(), HEADER_BYTES + 16_384);
    counter.add(b"one");
    let error = counter.contains(b"one").unwrap_err().to_string();
    assert!(error.contains("no membership"), "{error}");
    assert_eq!(counter.count().unwrap(), 1);

    let mut filter = Sketch::new(SketchOptions::membership_only(1_000, 0.01)).unwrap();
    let bytes = filter.to_bytes();
    assert_eq!(bytes.len(), HEADER_BYTES + (filter.shape().bits.div_ceil(8)) as usize);
    filter.add(b"one");
    assert!(filter.contains(b"one").unwrap());
    let error = filter.count().unwrap_err().to_string();
    assert!(error.contains("no count"), "{error}");
}

#[test]
fn saturation_is_reported_not_hidden() {
    let mut filter = Sketch::new(SketchOptions::membership_only(1_000, 0.01)).unwrap();
    assert!(!filter.saturated());
    add_range(&mut filter, "fill", 0, 2_000);
    assert!(filter.saturated(), "fill {}", filter.fill());

    let mut counter = Sketch::new(SketchOptions::count_only(0.01)).unwrap();
    add_range(&mut counter, "over", 0, 2_000);
    assert!(counter.saturated(), "count {}", counter.count().unwrap());
}

#[test]
fn the_sizing_formulas_hold_their_bounds() {
    assert_eq!(hll_precision(0.0001).unwrap(), 18);
    assert_eq!(hll_precision(0.5).unwrap(), 4);
    assert_eq!(hll_precision(0.01).unwrap(), 14);

    let (bits, k) = bloom_params(1_000_000, 0.01).unwrap();
    assert_eq!((bits, k), (9_585_059, 7));
    let rate = bloom_rate(bits, k, 1_000_000);
    assert!((0.005..0.02).contains(&rate), "rate {rate}");

    assert!(Sketch::new(SketchOptions {
        membership: None,
        count: None,
        ..Default::default()
    })
    .is_err());
    assert!(Sketch::new(SketchOptions::membership_only(0, 0.01)).is_err());
    assert!(Sketch::new(SketchOptions::membership_only(10, 0.0)).is_err());
    assert!(Sketch::new(SketchOptions::count_only(1.5)).is_err());
}

mod schema {
    use crate::{Database, Sketch, SketchOptions};

    fn path(file: &tempfile::NamedTempFile) -> String {
        file.path().display().to_string()
    }

    fn raw(path: &str) -> rusqlite::Connection {
        rusqlite::Connection::open(path).unwrap()
    }

    fn tables(path: &str) -> Vec<String> {
        let connection = raw(path);
        let mut statement = connection
            .prepare("SELECT name FROM sqlite_schema WHERE type='table' ORDER BY name")
            .unwrap();
        statement
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap()
    }

    #[tokio::test]
    async fn opening_a_file_creates_both_tables() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let db = Database::open(path(&file)).await.unwrap();
        let names = tables(&path(&file));
        assert!(names.contains(&"__beaver_sketches__".to_string()), "{names:?}");
        assert!(
            names.contains(&"__beaver_sketch_state__".to_string()),
            "{names:?}"
        );
        assert!(db.legacy_sketches().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_stored_sketch_loads_back() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let mut sketch = Sketch::new(SketchOptions::default()).unwrap();
        sketch.add(b"<1@mail.example>");
        let bytes = sketch.to_bytes();

        let db = Database::open(path(&file)).await.unwrap();
        drop(db);
        raw(&path(&file))
            .execute(
                "INSERT INTO __beaver_sketches__(name,type,capacity,error_rate,data)
                 VALUES ('seen','approx_set',1000000,0.01,?1)",
                [&bytes],
            )
            .unwrap();

        let db = Database::open(path(&file)).await.unwrap();
        let loaded = db.sketch_value("seen").await.unwrap().unwrap();
        assert!(loaded.contains(b"<1@mail.example>").unwrap());
        assert_eq!(loaded.to_bytes(), bytes);
        assert!(db.sketch_value("absent").await.unwrap().is_none());
    }

    #[tokio::test]
    async fn a_two_five_payload_is_moved_aside_not_read() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let db = Database::open(path(&file)).await.unwrap();
        drop(db);
        let old = vec![0xABu8; 1_000];
        raw(&path(&file))
            .execute(
                "INSERT INTO __beaver_sketches__(name,type,capacity,error_rate,data)
                 VALUES ('legacy','approx_set',1000,0.01,?1)",
                [&old],
            )
            .unwrap();

        let db = Database::open(path(&file)).await.unwrap();
        assert!(db.sketch_value("legacy").await.unwrap().is_none());
        let moved = db.legacy_sketches().await.unwrap();
        assert_eq!(moved, vec![("legacy".to_string(), 1_000)]);
        let live: i64 = raw(&path(&file))
            .query_row("SELECT count(*) FROM __beaver_sketches__", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(live, 0);
    }

    #[tokio::test]
    async fn a_payload_that_was_not_moved_is_refused_by_name() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let db = Database::open(path(&file)).await.unwrap();
        raw(&path(&file))
            .execute(
                "INSERT INTO __beaver_sketches__(name,type,capacity,error_rate,data)
                 VALUES ('late','approx_set',1000,0.01,?1)",
                [vec![0u8; 64]],
            )
            .unwrap();
        let error = db.sketch_value("late").await.unwrap_err().to_string();
        assert!(error.contains("3.0 upgrade"), "{error}");
    }

    #[tokio::test]
    async fn a_foreign_table_is_refused_instead_of_read() {
        let file = tempfile::NamedTempFile::new().unwrap();
        raw(&path(&file))
            .execute_batch("CREATE TABLE __beaver_sketches__(name TEXT, other TEXT)")
            .unwrap();
        let error = Database::open(path(&file)).await.err().expect("the file opened").to_string();
        assert!(error.contains("unexpected columns"), "{error}");
    }

    #[tokio::test]
    async fn a_view_in_place_of_the_table_is_refused() {
        let file = tempfile::NamedTempFile::new().unwrap();
        raw(&path(&file))
            .execute_batch(
                "CREATE VIEW __beaver_sketches__ AS SELECT 'a' AS name, 'b' AS type,
                 0 AS capacity, 0.0 AS error_rate, x'' AS data",
            )
            .unwrap();
        let error = Database::open(path(&file)).await.err().expect("the file opened").to_string();
        assert!(error.contains("expected a table"), "{error}");
    }

    #[tokio::test]
    async fn a_foreign_state_table_is_refused() {
        let file = tempfile::NamedTempFile::new().unwrap();
        drop(Database::open(path(&file)).await.unwrap());
        raw(&path(&file))
            .execute_batch("DROP TABLE __beaver_sketch_state__; CREATE TABLE __beaver_sketch_state__(name TEXT, nope TEXT)")
            .unwrap();
        let error = Database::open(path(&file)).await.err().expect("the file opened").to_string();
        assert!(error.contains("__beaver_sketch_state__"), "{error}");
    }
}

mod store {
    use crate::{Database, SketchOptions};

    fn path(file: &tempfile::NamedTempFile) -> String {
        file.path().display().to_string()
    }

    fn opts() -> SketchOptions {
        SketchOptions {
            capacity: 100_000,
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn an_add_does_not_touch_the_file_until_a_flush() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let db = Database::open(path(&file)).await.unwrap();
        let seen = db.sketch("seen", opts()).unwrap();
        seen.add(b"a").await.unwrap();
        assert!(seen.contains(b"a", false).await.unwrap());
        assert!(db.sketch_value("seen").await.unwrap().is_none());

        let stats = seen.stats().await.unwrap();
        assert_eq!(stats.pending, 1);
        assert!(!stats.exists);

        seen.flush().await.unwrap();
        let stored = db.sketch_value("seen").await.unwrap().unwrap();
        assert!(stored.contains(b"a").unwrap());
        let stats = seen.stats().await.unwrap();
        assert_eq!(stats.pending, 0);
        assert!(stats.exists);
        assert_eq!(stats.revision, 1);
    }

    #[tokio::test]
    async fn flush_every_writes_without_an_explicit_flush() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let db = Database::open(path(&file)).await.unwrap();
        let seen = db
            .sketch("seen", opts().flushing_every(2))
            .unwrap();
        seen.add(b"a").await.unwrap();
        assert!(db.sketch_value("seen").await.unwrap().is_none());
        seen.add(b"b").await.unwrap();
        assert!(db.sketch_value("seen").await.unwrap().is_some());
    }

    #[tokio::test]
    async fn a_second_process_sees_a_flush() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let writer = Database::open(path(&file)).await.unwrap();
        writer
            .sketch("seen", opts())
            .unwrap()
            .add(b"<1@mail.example>")
            .await
            .unwrap();
        writer.flush_sketches().await.unwrap();

        let reader = Database::open(path(&file)).await.unwrap();
        let seen = reader.sketch("seen", opts()).unwrap();
        assert!(seen.contains(b"<1@mail.example>", false).await.unwrap());
        assert!(!seen.contains(b"<2@mail.example>", false).await.unwrap());
        assert_eq!(seen.count().await.unwrap(), 1);
    }

    #[tokio::test]
    async fn a_second_writer_keeps_both_sides_of_a_union() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let first = Database::open(path(&file)).await.unwrap();
        let one = first.sketch("seen", opts()).unwrap();
        one.add(b"left").await.unwrap();
        one.flush().await.unwrap();

        let second = Database::open(path(&file)).await.unwrap();
        let two = second.sketch("seen", opts()).unwrap();
        two.add(b"right").await.unwrap();
        assert!(two.contains(b"left", false).await.unwrap());
        assert!(two.contains(b"right", false).await.unwrap());
        two.flush().await.unwrap();

        let reopened = Database::open(path(&file)).await.unwrap();
        let stored = reopened
            .sketch_value("seen")
            .await
            .unwrap()
            .expect("a flushed sketch");
        assert!(stored.contains(b"left").unwrap());
        assert!(stored.contains(b"right").unwrap());
    }

    #[tokio::test]
    async fn clear_deletes_the_row_and_the_arena() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let db = Database::open(path(&file)).await.unwrap();
        let seen = db.sketch("seen", opts()).unwrap();
        seen.add(b"a").await.unwrap();
        seen.flush().await.unwrap();
        assert!(db.sketch_value("seen").await.unwrap().is_some());

        seen.clear().await.unwrap();
        assert!(db.sketch_value("seen").await.unwrap().is_none());
        assert!(!seen.contains(b"a", false).await.unwrap());
        assert_eq!(seen.count().await.unwrap(), 0);
        assert_eq!(seen.stats().await.unwrap().revision, 0);

        let reopened = Database::open(path(&file)).await.unwrap();
        assert!(reopened.sketch_value("seen").await.unwrap().is_none());
    }

    #[tokio::test]
    async fn explicit_options_that_differ_are_refused() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let db = Database::open(path(&file)).await.unwrap();
        let small = db
            .sketch("seen", SketchOptions::membership_only(1_000, 0.01).explicit())
            .unwrap();
        small.add(b"a").await.unwrap();
        small.flush().await.unwrap();

        let other = db
            .sketch("seen", SketchOptions::membership_only(2_000, 0.01).explicit())
            .unwrap();
        let error = other.contains(b"a", false).await.err().expect("the size differs");
        assert!(error.to_string().contains("different options"), "{error}");
    }

    #[tokio::test]
    async fn two_managers_share_one_arena() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let db = Database::open(path(&file)).await.unwrap();
        let one = db.sketch("seen", opts()).unwrap();
        let two = db.sketch("seen", opts()).unwrap();
        one.add(b"a").await.unwrap();
        assert!(two.contains(b"a", false).await.unwrap());
        two.add(b"b").await.unwrap();
        assert_eq!(one.stats().await.unwrap().pending, 2);
        one.flush().await.unwrap();
        let stored = db.sketch_value("seen").await.unwrap().unwrap();
        assert!(stored.contains(b"a").unwrap());
        assert!(stored.contains(b"b").unwrap());
    }

    #[tokio::test]
    async fn merge_through_the_manager_is_the_union() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let db = Database::open(path(&file)).await.unwrap();
        let left = db.sketch("left", opts()).unwrap();
        let right = db.sketch("right", opts()).unwrap();
        for n in 0..2_000 {
            left.add(format!("left-{n}").as_bytes()).await.unwrap();
            right.add(format!("right-{n}").as_bytes()).await.unwrap();
        }
        left.merge(&right).await.unwrap();
        assert!(left.contains(b"left-7", false).await.unwrap());
        assert!(left.contains(b"right-7", false).await.unwrap());
        assert!(db.sketch_value("right").await.unwrap().is_some());
        let error = left.merge(&left).await.err().expect("a self merge");
        assert!(error.to_string().contains("itself"), "{error}");
    }

    #[tokio::test]
    async fn a_different_shape_cannot_be_merged() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let db = Database::open(path(&file)).await.unwrap();
        let small = db
            .sketch("small", SketchOptions::membership_only(10_000, 0.01))
            .unwrap();
        let large = db
            .sketch("large", SketchOptions::membership_only(20_000, 0.01))
            .unwrap();
        small.add(b"a").await.unwrap();
        large.add(b"b").await.unwrap();
        let error = small.merge(&large).await.err().expect("different shapes");
        assert!(error.to_string().contains("different shapes"), "{error}");
    }

    #[tokio::test]
    async fn a_second_of_pending_work_is_flushed_on_the_next_add() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let db = Database::open(path(&file)).await.unwrap();
        let seen = db.sketch("seen", opts()).unwrap();
        seen.add(b"early").await.unwrap();
        assert!(db.sketch_value("seen").await.unwrap().is_none());
        tokio::time::sleep(std::time::Duration::from_millis(1_100)).await;
        seen.add(b"late").await.unwrap();
        let stored = db.sketch_value("seen").await.unwrap().expect("the window");
        assert!(stored.contains(b"early").unwrap());
        // The window closed before this add, so the new one opens the next.
        assert!(!stored.contains(b"late").unwrap());
        assert_eq!(seen.stats().await.unwrap().pending, 1);
        assert!(seen.contains(b"late", true).await.unwrap());
    }

    #[tokio::test]
    async fn flush_sketches_writes_every_arena() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let db = Database::open(path(&file)).await.unwrap();
        db.sketch("one", opts()).unwrap().add(b"a").await.unwrap();
        db.sketch("two", opts()).unwrap().add(b"b").await.unwrap();
        db.flush_sketches().await.unwrap();

        let reopened = Database::open(path(&file)).await.unwrap();
        assert!(reopened.sketch_value("one").await.unwrap().is_some());
        assert!(reopened.sketch_value("two").await.unwrap().is_some());
    }

    #[tokio::test]
    async fn a_member_arriving_while_pending_is_not_lost() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let writer = Database::open(path(&file)).await.unwrap();
        writer
            .sketch("seen", opts())
            .unwrap()
            .add(b"early")
            .await
            .unwrap();
        writer.flush_sketches().await.unwrap();

        let late = Database::open(path(&file)).await.unwrap();
        let seen = late.sketch("seen", opts()).unwrap();
        seen.add(b"late").await.unwrap();
        assert!(seen.contains(b"early", false).await.unwrap());
        assert!(seen.contains(b"late", false).await.unwrap());
        seen.flush().await.unwrap();
    }
}
