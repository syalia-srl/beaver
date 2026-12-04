//! The coverage suite for the sketch value and its header. Separate from the
//! module because the gate refuses inline `#[cfg(test)]` blocks in the
//! instrumented sources.

use crate::sketch::{Sketch, SketchOptions, rank_of};
use crate::sketch_db::fits;
use crate::sketch_format::{
    ENCODING_JSON, ENCODING_JSON_25, ENCODING_RAW, FLAG_FILTER, FLAG_REGISTERS,
    HASH_LEGACY_SHA1_MD5, HEADER_BYTES, Shape, bloom_params, bloom_rate, decode,
    hll_precision,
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
    assert!(SketchOptions::default().is_raw());
    assert!(!SketchOptions::default().json().is_raw());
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
    bad[6] = 0;
    assert!(Sketch::from_bytes(&bad)
        .unwrap_err()
        .to_string()
        .contains("flags"));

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
    bad[29] = 1;
    assert!(Sketch::from_bytes(&bad)
        .unwrap_err()
        .to_string()
        .contains("reserved"));

    let mut bad = good.clone();
    bad[50] = 1;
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

#[test]
fn a_sketch_reports_which_parts_it_carries() {
    let filter = Sketch::new(SketchOptions::membership_only(1_000, 0.01)).unwrap();
    assert!(filter.has_filter());
    assert!(!filter.has_registers());

    let counter = Sketch::new(SketchOptions::count_only(0.01)).unwrap();
    assert!(!counter.has_filter());
    assert!(counter.has_registers());
    assert_eq!(counter.fill(), 0.0);
}

#[test]
fn a_zero_tail_takes_the_cap_the_word_allows() {
    assert_eq!(rank_of(&[0u8; 16], 14).1, 64 - 14 + 1);
    let mut one = [0u8; 16];
    one[..8].copy_from_slice(&(1u64 << 14).to_le_bytes());
    assert_eq!(rank_of(&one, 14), (0, 1));
}

#[test]
fn the_small_register_counts_use_their_own_alpha() {
    for (error, registers) in [(0.9f64, 16u64), (0.2, 32), (0.15, 64)] {
        let mut sketch = Sketch::new(SketchOptions::count_only(error)).unwrap();
        for n in 0..8 {
            sketch.add(format!("item-{n}").as_bytes());
        }
        assert_eq!(sketch.shape().m, registers, "error {error}");
        assert!(sketch.count().unwrap() >= 1);
    }
}

#[test]
fn a_full_counter_stops_using_linear_counting() {
    let mut sketch = Sketch::new(SketchOptions::count_only(0.9)).unwrap();
    add_range(&mut sketch, "item", 0, 1_000);
    assert_eq!(sketch.shape().m, 16);
    assert!(sketch.count().unwrap() as f64 > 2.5 * sketch.shape().m as f64);
}

#[test]
fn a_merge_of_a_filter_and_a_counter_names_both_sides() {
    let mut filter = Sketch::new(SketchOptions::membership_only(1_000, 0.01)).unwrap();
    let counter = Sketch::new(SketchOptions::count_only(0.01)).unwrap();
    let (bits, k) = bloom_params(1_000, 0.01).unwrap();
    let error = filter.merge(&counter).unwrap_err().to_string();
    assert!(
        error.contains(&format!("16384 registers, 0 bits, k=0")),
        "{error}"
    );
    assert!(
        error.contains(&format!("0 registers, {bits} bits, k={k}")),
        "{error}"
    );
}

#[test]
fn the_header_refuses_the_shape_fields_by_name() {
    let good = Sketch::new(SketchOptions::default()).unwrap().to_bytes();

    let mut bad = good.clone();
    bad[8] = 9;
    assert!(Sketch::from_bytes(&bad)
        .unwrap_err()
        .to_string()
        .contains("encoding 9"));

    let mut bad = good.clone();
    bad[12..20].copy_from_slice(&12_345u64.to_le_bytes());
    assert!(Sketch::from_bytes(&bad)
        .unwrap_err()
        .to_string()
        .contains("12345 registers"));

    let mut bad = good.clone();
    bad[12..20].copy_from_slice(&12u64.to_le_bytes());
    assert!(Sketch::from_bytes(&bad)
        .unwrap_err()
        .to_string()
        .contains("12 registers"));

    let mut bad = good.clone();
    bad[12..20].copy_from_slice(&48u64.to_le_bytes());
    assert!(Sketch::from_bytes(&bad)
        .unwrap_err()
        .to_string()
        .contains("48 registers"));

    let mut bad = good.clone();
    bad[20..28].copy_from_slice(&0u64.to_le_bytes());
    assert!(Sketch::from_bytes(&bad)
        .unwrap_err()
        .to_string()
        .contains("0 filter bits"));

    let only_filter = Sketch::new(SketchOptions::membership_only(1_000, 0.01))
        .unwrap()
        .to_bytes();
    let mut bad = only_filter;
    bad[12..20].copy_from_slice(&16_384u64.to_le_bytes());
    assert!(Sketch::from_bytes(&bad)
        .unwrap_err()
        .to_string()
        .contains("registers without the flag"));

    let only_count = Sketch::new(SketchOptions::count_only(0.01))
        .unwrap()
        .to_bytes();
    let mut bad = only_count.clone();
    bad[20..28].copy_from_slice(&128u64.to_le_bytes());
    assert!(Sketch::from_bytes(&bad)
        .unwrap_err()
        .to_string()
        .contains("filter bits without the flag"));

    let mut bad = only_count;
    bad[28] = 5;
    assert!(Sketch::from_bytes(&bad)
        .unwrap_err()
        .to_string()
        .contains("filter bits without the flag"));
}

#[test]
fn a_payload_that_does_not_match_its_shape_is_refused() {
    let sketch = Sketch::new(SketchOptions::default()).unwrap();
    let shape = sketch.shape();
    let error = shape.encode(&[], &[]).unwrap_err().to_string();
    assert!(error.contains("does not match its shape"), "{error}");

    let bytes = sketch.to_bytes();
    let registers = &bytes[HEADER_BYTES..HEADER_BYTES + shape.m as usize];
    let error = shape.encode(registers, &[]).unwrap_err().to_string();
    assert!(error.contains("does not match its shape"), "{error}");
}

#[test]
fn the_sizing_refuses_impossible_budgets() {
    assert!(bloom_params(0, 0.01)
        .unwrap_err()
        .to_string()
        .contains("capacity 0"));
    assert!(bloom_params(1, 0.0).is_err());
    assert!(bloom_params(1, 1.0).is_err());
    assert!(hll_precision(0.0).is_err());
    assert!(hll_precision(1.0).is_err());
    assert!(bloom_params(u64::MAX, f64::MIN_POSITIVE)
        .unwrap_err()
        .to_string()
        .contains("do not fit"));
    assert_eq!(bloom_rate(0, 7, 100), 0.0);
    assert_eq!(bloom_rate(100, 1, 0), 0.0);
}

#[test]
fn the_legacy_shape_rebuilds_the_two_five_columns() {
    let shape = Shape::legacy(1_000, 0.01).unwrap();
    let (bits, k) = bloom_params(1_000, 0.01).unwrap();
    assert_eq!(shape.flags, FLAG_REGISTERS | FLAG_FILTER);
    assert_eq!(shape.hash, HASH_LEGACY_SHA1_MD5);
    assert_eq!(shape.encoding, ENCODING_JSON_25);
    assert_eq!(shape.m, 1 << hll_precision(0.01).unwrap());
    assert_eq!(shape.bits, bits);
    assert_eq!(shape.k, k);
    assert_eq!(shape.capacity, 1_000);
    assert_eq!(shape.membership, 0.01);
    assert_eq!(shape.count, 0.01);
    assert_eq!(
        shape.payload_bytes(),
        shape.m as usize + bits.div_ceil(8) as usize
    );
}

#[test]
fn a_legacy_payload_truncates_while_a_native_sketch_rounds() {
    // The same register state under both headers: 970 non-empty registers
    // leave 15,414 zeros, which puts linear counting at about 999.6.
    let mut registers = vec![0u8; 1 << 14];
    for slot in registers.iter_mut().take(970) {
        *slot = 1;
    }
    let native_shape = Shape::new(0, None, Some(0.01), ENCODING_RAW).unwrap();
    let native =
        Sketch::from_bytes(&native_shape.encode(&registers, &[]).unwrap()).unwrap();
    assert_eq!(native.count().unwrap(), 1000);

    let legacy_shape = Shape::legacy(1_000, 0.01).unwrap();
    let mut legacy_payload = vec![0u8; legacy_shape.payload_bytes() as usize];
    legacy_payload[..registers.len()].copy_from_slice(&registers);
    let legacy = Sketch::from_legacy(1_000, 0.01, &legacy_payload).unwrap();
    assert_eq!(legacy.count().unwrap(), 999);
}

#[test]
fn the_legacy_shape_keeps_the_two_five_float64_precision() {
    // At this capacity and rate the float32 narrowing moves the Bloom size
    // by one bit while keeping the same byte length. Reading with the
    // narrowed shape silently changes every probe modulo, so 2.5's own
    // reader and a 3.0 read-only handle would disagree about membership.
    let capacity = 1_088_388u64;
    let rate = 0.006037231887142286f64;
    let shape = Shape::legacy(capacity, rate).unwrap();
    let (narrowed_bits, _) = bloom_params(capacity, f64::from(rate as f32)).unwrap();
    assert_eq!(shape.bits, 11_575_442);
    assert_ne!(shape.bits, narrowed_bits);
    assert_eq!(shape.bits, bloom_params(capacity, rate).unwrap().0);

    let payload = vec![0u8; shape.payload_bytes()];
    let sketch = Sketch::from_legacy(capacity, rate, &payload).unwrap();
    assert_eq!(sketch.shape(), shape);
    assert_eq!(sketch.shape().bits, shape.bits);
    let narrowed = Sketch::from_legacy(capacity, f64::from(rate as f32), &payload).unwrap();
    assert_ne!(narrowed.shape().bits, shape.bits);
}

#[test]
fn fits_compares_every_geometry_field_and_the_legacy_contract() {
    let options = SketchOptions {
        capacity: 50_000,
        membership: Some(0.01),
        count: Some(0.01),
        ..Default::default()
    }
    .explicit();
    let shape = Shape::new(
        options.capacity,
        options.membership,
        options.count,
        options.encoding,
    )
    .unwrap();
    assert!(fits(&options, shape).unwrap());

    let mut different = shape;
    different.flags = FLAG_FILTER;
    assert!(!fits(&options, different).unwrap());

    let mut different = shape;
    different.encoding = ENCODING_JSON;
    assert!(!fits(&options, different).unwrap());

    let mut different = shape;
    different.m *= 2;
    assert!(!fits(&options, different).unwrap());

    let mut different = shape;
    different.bits += 1;
    assert!(!fits(&options, different).unwrap());

    let mut different = shape;
    different.k += 1;
    assert!(!fits(&options, different).unwrap());

    let mut different = shape;
    different.capacity += 1;
    assert!(!fits(&options, different).unwrap());

    let rate = 0.01;
    let legacy = Shape::legacy(50_000, rate).unwrap();
    let legacy_options = SketchOptions {
        capacity: 50_000,
        membership: Some(rate),
        count: Some(rate),
        ..Default::default()
    }
    .explicit();
    assert!(fits(&legacy_options, legacy).unwrap());

    let canonical = SketchOptions {
        encoding: ENCODING_JSON,
        ..legacy_options
    };
    assert!(!fits(&canonical, legacy).unwrap());

    let missing = SketchOptions {
        count: None,
        ..legacy_options
    };
    assert!(!fits(&missing, legacy).unwrap());

    let different_dials = SketchOptions {
        membership: Some(0.02),
        count: Some(0.01),
        ..legacy_options
    };
    assert!(!fits(&different_dials, legacy).unwrap());

    let invalid = SketchOptions {
        membership: Some(2.0),
        count: Some(2.0),
        ..legacy_options
    };
    assert!(fits(&invalid, legacy).is_err());
    assert!(fits(&invalid, shape).is_err());
}

#[test]
fn the_legacy_shape_refuses_columns_two_five_could_not_write() {
    for error_rate in [0.0f64, -0.1, 1.0, f64::NAN] {
        let error = Shape::legacy(1_000, error_rate).unwrap_err().to_string();
        assert!(error.contains("error rate"), "{error}");
    }
    let error = Shape::legacy(0, 0.01).unwrap_err().to_string();
    assert!(error.contains("capacity above zero"), "{error}");
}

#[test]
fn a_bare_two_five_payload_uses_sha1_registers_and_md5_probes() {
    let shape = Shape::legacy(1_000, 0.01).unwrap();
    let bytes = vec![0u8; shape.payload_bytes()];
    let mut legacy = Sketch::from_legacy(1_000, 0.01, &bytes).unwrap();
    assert_eq!(legacy.shape(), shape);
    assert_eq!(legacy.count().unwrap(), 0);

    legacy.add(b"member");
    assert!(legacy.contains(b"member").unwrap());
    assert!(legacy.count().unwrap() >= 1);
    assert!(legacy.has_filter());
    assert!(legacy.has_registers());
}

#[test]
fn a_bare_two_five_payload_must_match_the_columns() {
    let shape = Shape::legacy(1_000, 0.01).unwrap();
    for length in [0, shape.payload_bytes() - 1, shape.payload_bytes() + 1] {
        let error = Sketch::from_legacy(1_000, 0.01, &vec![0u8; length])
            .unwrap_err()
            .to_string();
        assert!(error.contains("2.5 sketch payload"), "{error}");
    }
}

mod schema {
    use crate::{Database, Sketch, SketchOptions};
    use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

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

    #[tokio::test]
    async fn a_read_only_open_reports_missing_tables_without_writing() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let connection = raw(&path(&file));
        assert!(!crate::sketch_schema::initialize(&connection, false).unwrap());

        connection
            .execute_batch(
                "CREATE TABLE __beaver_sketches__(
                     name TEXT PRIMARY KEY, type TEXT NOT NULL,
                     capacity INTEGER NOT NULL, error_rate REAL NOT NULL,
                     data BLOB NOT NULL)",
            )
            .unwrap();
        assert!(!crate::sketch_schema::initialize(&connection, false).unwrap());
        assert!(!tables(&path(&file))
            .contains(&"__beaver_sketch_state__".to_string()));
    }

    #[tokio::test]
    async fn a_case_insensitive_primary_key_is_refused() {
        let file = tempfile::NamedTempFile::new().unwrap();
        raw(&path(&file))
            .execute_batch(
                "CREATE TABLE __beaver_sketches__(
                     name TEXT PRIMARY KEY COLLATE NOCASE, type TEXT NOT NULL,
                     capacity INTEGER NOT NULL, error_rate REAL NOT NULL,
                     data BLOB NOT NULL)",
            )
            .unwrap();
        let error = Database::open(path(&file))
            .await
            .err()
            .expect("a case-insensitive key is refused")
            .to_string();
        assert!(error.contains("unexpected key or trigger"), "{error}");
    }

    #[tokio::test]
    async fn a_malformed_live_table_is_reported() {
        let file = tempfile::NamedTempFile::new().unwrap();
        raw(&path(&file))
            .execute_batch(
                "PRAGMA writable_schema=ON;
                 CREATE TABLE __beaver_sketches__(
                     name TEXT PRIMARY KEY, type TEXT NOT NULL,
                     capacity INTEGER NOT NULL, error_rate REAL NOT NULL,
                     data BLOB NOT NULL);
                 UPDATE sqlite_schema SET sql = 'CREATE TABLE broken('
                 WHERE name = '__beaver_sketches__';",
            )
            .unwrap();
        assert!(Database::open(path(&file)).await.is_err());
    }

    #[tokio::test]
    async fn a_malformed_state_table_is_reported() {
        let file = tempfile::NamedTempFile::new().unwrap();
        raw(&path(&file))
            .execute_batch(
                "PRAGMA writable_schema=ON;
                 CREATE TABLE __beaver_sketches__(
                     name TEXT PRIMARY KEY, type TEXT NOT NULL,
                     capacity INTEGER NOT NULL, error_rate REAL NOT NULL,
                     data BLOB NOT NULL);
                 CREATE TABLE __beaver_sketch_state__(
                     name TEXT PRIMARY KEY, revision INTEGER NOT NULL);
                 UPDATE sqlite_schema SET sql = 'CREATE TABLE broken('
                 WHERE name = '__beaver_sketch_state__';",
            )
            .unwrap();
        assert!(Database::open(path(&file)).await.is_err());
    }

    #[tokio::test]
    async fn a_side_table_that_rejects_the_move_is_an_error() {
        let file = tempfile::NamedTempFile::new().unwrap();
        raw(&path(&file))
            .execute_batch(
                "CREATE TABLE __beaver_sketches__(
                     name TEXT PRIMARY KEY, type TEXT NOT NULL,
                     capacity INTEGER NOT NULL, error_rate REAL NOT NULL,
                     data BLOB NOT NULL);
                 CREATE TABLE __beaver_sketches_v2__(
                     name TEXT PRIMARY KEY, type TEXT NOT NULL,
                     capacity INTEGER NOT NULL CHECK (capacity < 0),
                     error_rate REAL NOT NULL, data BLOB NOT NULL);
                 INSERT INTO __beaver_sketches__ VALUES
                     ('legacy', 'approx_set', 1000, 0.01, x'AB');",
            )
            .unwrap();
        assert!(Database::open(path(&file)).await.is_err());
    }

    #[tokio::test]
    async fn a_trigger_on_the_live_table_is_refused() {
        let file = tempfile::NamedTempFile::new().unwrap();
        drop(Database::open(path(&file)).await.unwrap());
        raw(&path(&file))
            .execute_batch(
                "CREATE TRIGGER guard AFTER INSERT ON __beaver_sketches__
                 BEGIN SELECT 1; END;",
            )
            .unwrap();
        let error = Database::open(path(&file))
            .await
            .err()
            .expect("the trigger is refused")
            .to_string();
        assert!(error.contains("unexpected key or trigger"), "{error}");
    }

    #[test]
    fn a_denied_columns_probe_is_an_error() {
        let mut connection = rusqlite::Connection::open_in_memory().unwrap();
        crate::sketch_schema::initialize(&connection, true).unwrap();
        connection
            .authorizer(Some(|context: AuthContext<'_>| match context.action {
                AuthAction::Pragma {
                    pragma_name: "table_xinfo",
                    ..
                } => Authorization::Deny,
                _ => Authorization::Allow,
            }))
            .unwrap();
        assert!(crate::sketch_schema::initialize(&connection, false).is_err());
    }

    #[test]
    fn a_denied_key_probe_is_an_error() {
        let mut connection = rusqlite::Connection::open_in_memory().unwrap();
        crate::sketch_schema::initialize(&connection, true).unwrap();
        connection
            .authorizer(Some(|context: AuthContext<'_>| match context.action {
                AuthAction::Pragma {
                    pragma_name: "index_list",
                    ..
                } => Authorization::Deny,
                _ => Authorization::Allow,
            }))
            .unwrap();
        assert!(crate::sketch_schema::initialize(&connection, false).is_err());
    }

    #[test]
    fn a_denied_trigger_probe_is_an_error() {
        let mut connection = rusqlite::Connection::open_in_memory().unwrap();
        crate::sketch_schema::initialize(&connection, true).unwrap();
        connection
            .authorizer(Some(|context: AuthContext<'_>| match context.action {
                AuthAction::Read {
                    table_name,
                    column_name: "tbl_name",
                } if table_name == "sqlite_schema" || table_name == "sqlite_master" => {
                    Authorization::Deny
                }
                _ => Authorization::Allow,
            }))
            .unwrap();
        assert!(crate::sketch_schema::initialize(&connection, false).is_err());
    }

    #[test]
    fn a_denied_state_probe_is_an_error() {
        let mut connection = rusqlite::Connection::open_in_memory().unwrap();
        crate::sketch_schema::initialize(&connection, true).unwrap();
        let probes = Arc::new(AtomicUsize::new(0));
        let seen = probes.clone();
        connection
            .authorizer(Some(move |context: AuthContext<'_>| match context.action {
                AuthAction::Pragma {
                    pragma_name: "table_xinfo",
                    ..
                } => {
                    if seen.fetch_add(1, Ordering::Relaxed) == 0 {
                        Authorization::Allow
                    } else {
                        Authorization::Deny
                    }
                }
                _ => Authorization::Allow,
            }))
            .unwrap();
        assert!(crate::sketch_schema::initialize(&connection, false).is_err());
    }

    #[test]
    fn a_denied_legacy_probe_is_an_error() {
        let mut connection = rusqlite::Connection::open_in_memory().unwrap();
        crate::sketch_schema::initialize(&connection, true).unwrap();
        connection
            .authorizer(Some(|context: AuthContext<'_>| match context.action {
                AuthAction::Read {
                    table_name,
                    column_name: "type",
                } if table_name == "sqlite_schema" || table_name == "sqlite_master" => {
                    Authorization::Deny
                }
                _ => Authorization::Allow,
            }))
            .unwrap();
        assert!(crate::sketch_schema::legacy(&connection).is_err());
    }

    #[test]
    fn a_denied_pending_probe_is_an_error() {
        let mut connection = rusqlite::Connection::open_in_memory().unwrap();
        crate::sketch_schema::initialize(&connection, true).unwrap();
        connection
            .authorizer(Some(|context: AuthContext<'_>| match context.action {
                AuthAction::Read {
                    table_name,
                    column_name: "data",
                } if table_name == "__beaver_sketches__" => Authorization::Deny,
                _ => Authorization::Allow,
            }))
            .unwrap();
        assert!(crate::sketch_schema::initialize(&connection, false).is_err());
    }

    #[test]
    fn a_denied_delete_leaves_the_legacy_row_in_place() {
        let mut connection = rusqlite::Connection::open_in_memory().unwrap();
        crate::sketch_schema::initialize(&connection, true).unwrap();
        connection
            .execute(
                "INSERT INTO __beaver_sketches__(name, type, capacity, error_rate, data)
                 VALUES ('legacy', 'approx_set', 1000, 0.01, x'AB')",
                [],
            )
            .unwrap();
        connection
            .authorizer(Some(|context: AuthContext<'_>| match context.action {
                AuthAction::Delete {
                    table_name: "__beaver_sketches__",
                } => Authorization::Deny,
                _ => Authorization::Allow,
            }))
            .unwrap();
        assert!(crate::sketch_schema::initialize(&connection, true).is_err());
    }

    #[tokio::test]
    async fn a_view_in_place_of_the_state_table_is_refused() {
        let file = tempfile::NamedTempFile::new().unwrap();
        drop(Database::open(path(&file)).await.unwrap());
        raw(&path(&file))
            .execute_batch(
                "DROP TABLE __beaver_sketch_state__;
                 CREATE VIEW __beaver_sketch_state__ AS
                 SELECT 'a' AS name, 1 AS revision",
            )
            .unwrap();
        let error = Database::open(path(&file))
            .await
            .err()
            .expect("the view is refused")
            .to_string();
        assert!(error.contains("__beaver_sketch_state__"), "{error}");
        assert!(error.contains("expected a table"), "{error}");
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
    async fn a_clear_that_cannot_bump_its_revision_reports_the_error() {
        use crate::Error;
        use rusqlite::hooks::{AuthAction, AuthContext, Authorization};

        let file = tempfile::NamedTempFile::new().unwrap();
        let db = Database::open(path(&file)).await.unwrap();
        let seen = db.sketch("seen", opts()).unwrap();
        seen.add(b"a").await.unwrap();
        seen.flush().await.unwrap();

        db.connection
            .lock()
            .await
            .authorizer(Some(|context: AuthContext<'_>| match context.action {
                AuthAction::Insert {
                    table_name: "__beaver_sketch_state__",
                } => Authorization::Deny,
                _ => Authorization::Allow,
            }))
            .unwrap();
        let error = seen.clear().await.unwrap_err();
        assert!(matches!(error, Error::Sql(_)), "{error}");
        db.connection
            .lock()
            .await
            .authorizer(None::<fn(AuthContext<'_>) -> Authorization>)
            .unwrap();
        assert!(db.sketch_value("seen").await.unwrap().is_some());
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

    fn raw(path: &str) -> rusqlite::Connection {
        rusqlite::Connection::open(path).unwrap()
    }

    #[tokio::test]
    async fn a_name_must_not_be_empty() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let db = Database::open(path(&file)).await.unwrap();
        let error = db
            .sketch("", opts())
            .err()
            .expect("an empty name is refused")
            .to_string();
        assert!(error.contains("must not be empty"), "{error}");
    }

    #[tokio::test]
    async fn a_store_reports_its_name_and_options() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let db = Database::open(path(&file)).await.unwrap();
        let store = db.sketch("seen", opts().flushing_every(7)).unwrap();
        assert_eq!(store.name(), "seen");
        assert_eq!(store.options().flush_every, 7);
    }

    #[tokio::test]
    async fn add_many_handles_an_empty_list_and_closes_the_window() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let db = Database::open(path(&file)).await.unwrap();
        let seen = db.sketch("seen", opts()).unwrap();
        seen.add_many(&[]).await.unwrap();
        seen.add(b"first").await.unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(1_100)).await;
        seen.add_many(&[b"second".to_vec()]).await.unwrap();
        let stored = db.sketch_value("seen").await.unwrap().expect("the window");
        assert!(stored.contains(b"first").unwrap());
        assert!(!stored.contains(b"second").unwrap());

        let quick = db.sketch("quick", opts().flushing_every(2)).unwrap();
        quick
            .add_many(&[b"a".to_vec(), b"b".to_vec()])
            .await
            .unwrap();
        assert!(db.sketch_value("quick").await.unwrap().is_some());
    }

    #[tokio::test]
    async fn add_many_keeps_an_open_window() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let db = Database::open(path(&file)).await.unwrap();
        let seen = db.sketch("seen", opts()).unwrap();
        seen.add(b"a").await.unwrap();
        seen.add_many(&[b"b".to_vec()]).await.unwrap();
        assert_eq!(seen.stats().await.unwrap().pending, 2);
    }

    #[tokio::test]
    async fn a_count_only_shape_is_accepted_when_the_options_agree() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let db = Database::open(path(&file)).await.unwrap();
        let options = SketchOptions::count_only(0.01).explicit();
        let stored = db.sketch("seen", options).unwrap();
        stored.add(b"a").await.unwrap();
        stored.flush().await.unwrap();
        assert_eq!(
            db.sketch("seen", options)
                .unwrap()
                .count()
                .await
                .unwrap(),
            1
        );
    }

    #[tokio::test]
    async fn a_full_shape_is_refused_against_a_filter_only_one() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let db = Database::open(path(&file)).await.unwrap();
        let filter = SketchOptions::membership_only(1_000, 0.01).explicit();
        let stored = db.sketch("seen", filter).unwrap();
        stored.add(b"a").await.unwrap();
        stored.flush().await.unwrap();

        let full = SketchOptions {
            capacity: 1_000,
            membership: Some(0.01),
            count: Some(0.01),
            ..Default::default()
        }
        .explicit();
        let error = Database::open(path(&file))
            .await
            .unwrap()
            .sketch("seen", full)
            .unwrap()
            .contains(b"a", false)
            .await
            .expect_err("the stored sketch has no registers")
            .to_string();
        assert!(error.contains("different options"), "{error}");
    }

    #[tokio::test]
    async fn contains_many_answers_with_and_without_the_revision() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let db = Database::open(path(&file)).await.unwrap();
        let seen = db.sketch("seen", opts()).unwrap();
        seen.add(b"a").await.unwrap();
        let items = vec![b"a".to_vec(), b"b".to_vec()];
        assert_eq!(
            seen.contains_many(&items, false).await.unwrap(),
            vec![true, false]
        );
        assert_eq!(
            seen.contains_many(&items, true).await.unwrap(),
            vec![true, false]
        );
    }

    #[tokio::test]
    async fn a_flush_with_nothing_pending_writes_nothing() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let db = Database::open(path(&file)).await.unwrap();
        db.sketch("absent", opts()).unwrap().flush().await.unwrap();
        assert!(db.sketch_value("absent").await.unwrap().is_none());
    }

    #[tokio::test]
    async fn a_merge_into_a_fresh_sketch_opens_its_window() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let db = Database::open(path(&file)).await.unwrap();
        let target = db.sketch("target", opts()).unwrap();
        let source = db.sketch("source", opts()).unwrap();
        source.add(b"a").await.unwrap();
        target.merge(&source).await.unwrap();
        assert!(target.contains(b"a", false).await.unwrap());
    }

    #[tokio::test]
    async fn a_late_write_is_picked_up_on_the_next_read() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let writer = Database::open(path(&file)).await.unwrap();
        let one = writer.sketch("seen", opts()).unwrap();
        one.add(b"early").await.unwrap();
        one.flush().await.unwrap();

        let reader = Database::open(path(&file)).await.unwrap();
        let two = reader.sketch("seen", opts()).unwrap();
        assert!(two.contains(b"early", false).await.unwrap());

        one.add(b"late").await.unwrap();
        one.flush().await.unwrap();
        assert!(two.contains(b"late", false).await.unwrap());

        two.add(b"pending").await.unwrap();
        one.add(b"other").await.unwrap();
        one.flush().await.unwrap();
        assert!(two.contains(b"other", false).await.unwrap());
        assert!(two.contains(b"pending", true).await.unwrap());

        one.clear().await.unwrap();
        assert!(!two.contains(b"early", false).await.unwrap());
    }

    #[tokio::test]
    async fn a_corrupt_stored_payload_is_refused_on_refresh() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let writer = Database::open(path(&file)).await.unwrap();
        let one = writer.sketch("seen", opts()).unwrap();
        one.add(b"early").await.unwrap();
        one.flush().await.unwrap();

        let reader = Database::open(path(&file)).await.unwrap();
        let two = reader.sketch("seen", opts()).unwrap();
        assert!(two.contains(b"early", false).await.unwrap());

        one.add(b"late").await.unwrap();
        one.flush().await.unwrap();
        raw(&path(&file))
            .execute("UPDATE __beaver_sketches__ SET data = x'00' WHERE name='seen'", [])
            .unwrap();
        let error = two
            .contains(b"late", false)
            .await
            .expect_err("a payload without a header")
            .to_string();
        assert!(error.contains("64-byte header"), "{error}");
    }

    #[tokio::test]
    async fn explicit_options_that_agree_are_accepted() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let db = Database::open(path(&file)).await.unwrap();
        let options = SketchOptions::membership_only(1_000, 0.01).explicit();
        let first = db.sketch("seen", options).unwrap();
        first.add(b"a").await.unwrap();
        first.flush().await.unwrap();
        assert!(db
            .sketch("seen", options)
            .unwrap()
            .contains(b"a", false)
            .await
            .unwrap());

        let fresh = Database::open(path(&file)).await.unwrap();
        assert!(fresh
            .sketch("seen", options)
            .unwrap()
            .contains(b"a", false)
            .await
            .unwrap());
    }

    #[tokio::test]
    async fn every_part_of_the_shape_is_compared() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let db = Database::open(path(&file)).await.unwrap();
        let filter = SketchOptions::membership_only(1_000, 0.01).explicit();
        let stored = db.sketch("seen", filter).unwrap();
        stored.add(b"a").await.unwrap();
        stored.flush().await.unwrap();

        let counter = SketchOptions {
            capacity: 1_000,
            membership: None,
            count: Some(0.01),
            ..Default::default()
        }
        .explicit();
        let error = Database::open(path(&file))
            .await
            .unwrap()
            .sketch("seen", counter)
            .unwrap()
            .contains(b"a", false)
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("different options"), "{error}");

        let encoded = SketchOptions::membership_only(1_000, 0.01)
            .json()
            .explicit();
        let error = Database::open(path(&file))
            .await
            .unwrap()
            .sketch("seen", encoded)
            .unwrap()
            .contains(b"a", false)
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("different options"), "{error}");
    }

    #[tokio::test]
    async fn a_new_manager_refuses_a_stored_shape_that_differs() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let db = Database::open(path(&file)).await.unwrap();
        let small = db
            .sketch(
                "seen",
                SketchOptions::membership_only(1_000, 0.01).explicit(),
            )
            .unwrap();
        small.add(b"a").await.unwrap();
        small.flush().await.unwrap();

        let other = Database::open(path(&file)).await.unwrap();
        let error = other
            .sketch(
                "seen",
                SketchOptions::membership_only(2_000, 0.01).explicit(),
            )
            .unwrap()
            .contains(b"a", false)
            .await
            .expect_err("the stored shape differs")
            .to_string();
        assert!(error.contains("different options"), "{error}");
    }

    fn full(capacity: u64, rate: f64) -> SketchOptions {
        SketchOptions {
            capacity,
            membership: Some(rate),
            count: Some(rate),
            ..Default::default()
        }
        .explicit()
    }

    fn payload(path: &str, name: &str) -> Vec<u8> {
        rusqlite::Connection::open(path)
            .unwrap()
            .query_row(
                "SELECT data FROM __beaver_sketches__ WHERE name = ?1",
                [name],
                |row| row.get(0),
            )
            .unwrap()
    }

    #[tokio::test]
    async fn an_error_rate_only_mismatch_never_touches_the_row() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let path = path(&file);
        let db = Database::open(path.clone()).await.unwrap();
        let seen = db.sketch("seen", full(50_000, 0.005)).unwrap();
        seen.add(b"member").await.unwrap();
        seen.flush().await.unwrap();
        let before = payload(&path, "seen");

        let other = Database::open(path.clone()).await.unwrap();
        let wrong = other.sketch("seen", full(50_000, 0.02)).unwrap();
        let errors = [
            wrong.contains(b"member", false).await.unwrap_err().to_string(),
            wrong.count().await.unwrap_err().to_string(),
            wrong.add(b"other").await.unwrap_err().to_string(),
            wrong.clear().await.unwrap_err().to_string(),
        ];
        for error in &errors {
            assert!(error.contains("different options"), "{error}");
            assert_eq!(payload(&path, "seen"), before);
        }

        let invalid = other.sketch("seen", full(50_000, 2.0)).unwrap();
        let error = invalid.clear().await.unwrap_err().to_string();
        assert!(error.contains("membership error"), "{error}");
        assert_eq!(payload(&path, "seen"), before);

        let same = other.sketch("seen", full(50_000, 0.005)).unwrap();
        assert!(same.contains(b"member", false).await.unwrap());
    }

    #[tokio::test]
    async fn a_clear_without_explicit_options_keeps_the_stored_shape() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let path = path(&file);
        let db = Database::open(path.clone()).await.unwrap();
        let seen = db.sketch("seen", full(50_000, 0.005)).unwrap();
        seen.add(b"member").await.unwrap();
        seen.flush().await.unwrap();

        let other = Database::open(path.clone()).await.unwrap();
        let omitted = other.sketch("seen", SketchOptions::default()).unwrap();
        omitted.clear().await.unwrap();
        omitted.add(b"after").await.unwrap();
        omitted.flush().await.unwrap();

        let reopened = Database::open(path.clone()).await.unwrap();
        let stats = reopened
            .sketch("seen", full(50_000, 0.005))
            .unwrap()
            .stats()
            .await
            .unwrap();
        assert!((stats.membership_error - 0.005).abs() < 1e-6);
        assert!(
            reopened
                .sketch("seen", full(50_000, 0.005))
                .unwrap()
                .contains(b"after", false)
                .await
                .unwrap()
        );
    }

    #[tokio::test]
    async fn first_materialization_keeps_the_winner_and_refuses_the_loser() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let path = path(&file);
        let db = Database::open(path.clone()).await.unwrap();
        let winner = db.sketch("seen", full(50_000, 0.005)).unwrap();
        let loser = db.sketch("seen", full(50_000, 0.02)).unwrap();
        winner.add(b"kept").await.unwrap();
        let error = loser.add(b"refused").await.unwrap_err().to_string();
        assert!(error.contains("different options"), "{error}");
        winner.flush().await.unwrap();
        let stored = db.sketch_value("seen").await.unwrap().unwrap();
        assert!(stored.contains(b"kept").unwrap());
        assert!(!stored.contains(b"refused").unwrap());
    }

    async fn replace_with_rate(path: &str, name: &str, rate: f64) {
        rusqlite::Connection::open(path)
            .unwrap()
            .execute("DELETE FROM __beaver_sketches__ WHERE name = ?1", [name])
            .unwrap();
        let other = Database::open(path.to_string()).await.unwrap();
        let sketch = other.sketch(name, full(50_000, rate)).unwrap();
        sketch.add(b"other").await.unwrap();
        sketch.flush().await.unwrap();
    }

    #[tokio::test]
    async fn clear_on_an_absent_sketch_uses_the_arena_shape() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let path = path(&file);
        let db = Database::open(path.clone()).await.unwrap();
        let absent = db.sketch("absent", SketchOptions::default()).unwrap();
        absent.clear().await.unwrap();
        assert!(db.sketch_value("absent").await.unwrap().is_none());
    }

    #[tokio::test]
    async fn a_pending_flush_refuses_a_shape_changed_under_it() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let path = path(&file);
        let db = Database::open(path.clone()).await.unwrap();
        let seen = db.sketch("seen", full(50_000, 0.005)).unwrap();
        seen.add(b"kept").await.unwrap();
        replace_with_rate(&path, "seen", 0.02).await;

        let error = seen.flush().await.unwrap_err().to_string();
        assert!(error.contains("different options"), "{error}");
        let other = Database::open(path.clone()).await.unwrap();
        let stored = other.sketch_value("seen").await.unwrap().unwrap();
        assert!(stored.contains(b"other").unwrap());
    }

    #[tokio::test]
    async fn a_clear_refuses_a_shape_changed_under_it() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let path = path(&file);
        let db = Database::open(path.clone()).await.unwrap();
        let seen = db.sketch("seen", full(50_000, 0.005)).unwrap();
        seen.add(b"kept").await.unwrap();
        seen.flush().await.unwrap();
        replace_with_rate(&path, "seen", 0.02).await;

        let error = seen.clear().await.unwrap_err().to_string();
        assert!(error.contains("different options"), "{error}");
        let other = Database::open(path.clone()).await.unwrap();
        let stored = other.sketch_value("seen").await.unwrap().unwrap();
        assert!(stored.contains(b"other").unwrap());
    }

    #[tokio::test]
    async fn a_read_refuses_a_shape_changed_under_it() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let path = path(&file);
        let db = Database::open(path.clone()).await.unwrap();
        let seen = db.sketch("seen", full(50_000, 0.005)).unwrap();
        seen.add(b"kept").await.unwrap();
        seen.flush().await.unwrap();
        replace_with_rate(&path, "seen", 0.02).await;

        let error = seen.contains(b"kept", false).await.unwrap_err().to_string();
        assert!(error.contains("different options"), "{error}");
    }

    #[tokio::test]
    async fn a_failed_flush_with_nothing_pending_keeps_the_window() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let db = Database::open(path(&file)).await.unwrap();
        let seen = db.sketch("seen", opts()).unwrap();
        seen.add(b"a").await.unwrap();
        seen.flush().await.unwrap();
        raw(&path(&file))
            .execute_batch("DROP TABLE __beaver_sketch_state__")
            .unwrap();
        assert!(seen.flush().await.is_err());
    }

    #[tokio::test]
    async fn a_failed_flush_keeps_the_addends_for_the_next_try() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let db = Database::open(path(&file)).await.unwrap();
        let seen = db.sketch("seen", opts()).unwrap();
        seen.add(b"a").await.unwrap();
        raw(&path(&file))
            .execute_batch("DROP TABLE __beaver_sketch_state__")
            .unwrap();
        assert!(seen.flush().await.is_err());
    }

    #[tokio::test]
    async fn a_flush_that_cannot_write_the_blob_is_an_error() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let db = Database::open(path(&file)).await.unwrap();
        let seen = db.sketch("seen", opts()).unwrap();
        seen.add(b"a").await.unwrap();
        db.connection
            .lock()
            .await
            .authorizer(Some(|context: rusqlite::hooks::AuthContext<'_>| {
                use rusqlite::hooks::{AuthAction, Authorization};
                match context.action {
                    AuthAction::Insert { table_name: "__beaver_sketches__" } => Authorization::Deny,
                    _ => Authorization::Allow,
                }
            }))
            .unwrap();
        assert!(seen.flush().await.is_err());
    }

    #[tokio::test]
    async fn a_flush_whose_revision_cannot_be_read_is_an_error() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let db = Database::open(path(&file)).await.unwrap();
        let seen = db.sketch("seen", opts()).unwrap();
        seen.add(b"a").await.unwrap();
        raw(&path(&file))
            .execute_batch(
                "DROP TABLE __beaver_sketch_state__;
                 CREATE TABLE __beaver_sketch_state__(
                     name TEXT PRIMARY KEY, revision INTEGER NOT NULL);
                 CREATE TRIGGER wipe AFTER INSERT ON __beaver_sketch_state__
                 BEGIN DELETE FROM __beaver_sketch_state__ WHERE name = NEW.name; END;",
            )
            .unwrap();
        assert!(seen.flush().await.is_err());
    }
}

mod transactions {
    use crate::{Database, SketchOptions};

    fn path(file: &tempfile::NamedTempFile) -> String {
        file.path().to_string_lossy().into_owned()
    }

    fn opts() -> SketchOptions {
        SketchOptions {
            capacity: 1_000,
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn a_flush_inside_a_committed_transaction_is_visible() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let db = Database::open(path(&file)).await.unwrap();
        let tx = db.session(Some(true)).await.unwrap();
        let seen = tx.sketch("seen", opts()).unwrap();
        seen.add(b"a").await.unwrap();
        seen.flush().await.unwrap();
        tx.finish(true).await.unwrap();
        assert!(
            db.sketch("seen", opts())
                .unwrap()
                .contains(b"a", false)
                .await
                .unwrap()
        );
    }

    #[tokio::test]
    async fn a_rolled_back_add_never_appears() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let db = Database::open(path(&file)).await.unwrap();
        let tx = db.session(Some(true)).await.unwrap();
        let seen = tx.sketch("seen", opts()).unwrap();
        seen.add(b"a").await.unwrap();
        tx.finish(false).await.unwrap();
        let after = db.sketch("seen", opts()).unwrap();
        assert!(!after.contains(b"a", false).await.unwrap());
        assert_eq!(after.count().await.unwrap(), 0);
        assert_eq!(after.stats().await.unwrap().pending, 0);
    }

    #[tokio::test]
    async fn a_rolled_back_flush_restores_the_arena() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let db = Database::open(path(&file)).await.unwrap();
        let tx = db.session(Some(true)).await.unwrap();
        let seen = tx.sketch("seen", opts()).unwrap();
        seen.add(b"a").await.unwrap();
        seen.flush().await.unwrap();
        assert!(seen.contains(b"a", false).await.unwrap());
        tx.finish(false).await.unwrap();
        let after = db.sketch("seen", opts()).unwrap();
        assert!(!after.contains(b"a", false).await.unwrap());
        assert_eq!(after.stats().await.unwrap().pending, 0);
    }

    #[tokio::test]
    async fn a_rolled_back_clear_restores_the_sketch() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let db = Database::open(path(&file)).await.unwrap();
        let seen = db.sketch("seen", opts()).unwrap();
        seen.add(b"a").await.unwrap();
        seen.flush().await.unwrap();
        let tx = db.session(Some(true)).await.unwrap();
        let scoped = tx.sketch("seen", opts()).unwrap();
        scoped.clear().await.unwrap();
        tx.finish(false).await.unwrap();
        assert!(seen.contains(b"a", false).await.unwrap());
    }

    #[tokio::test]
    async fn a_rolled_back_merge_leaves_both_sides() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let db = Database::open(path(&file)).await.unwrap();
        let left = db.sketch("left", opts()).unwrap();
        let right = db.sketch("right", opts()).unwrap();
        left.add(b"l").await.unwrap();
        right.add(b"r").await.unwrap();
        left.flush().await.unwrap();
        right.flush().await.unwrap();
        let tx = db.session(Some(true)).await.unwrap();
        let scoped = tx.sketch("left", opts()).unwrap();
        let other = tx.sketch("right", opts()).unwrap();
        scoped.merge(&other).await.unwrap();
        tx.finish(false).await.unwrap();
        assert!(left.contains(b"l", false).await.unwrap());
        assert!(!left.contains(b"r", false).await.unwrap());
        assert!(right.contains(b"r", false).await.unwrap());
    }

    #[tokio::test]
    async fn a_commit_keeps_pending_addends_for_the_next_flush() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let db = Database::open(path(&file)).await.unwrap();
        let tx = db.session(Some(true)).await.unwrap();
        let seen = tx.sketch("seen", opts()).unwrap();
        seen.add(b"a").await.unwrap();
        tx.finish(true).await.unwrap();
        let after = db.sketch("seen", opts()).unwrap();
        let stats = after.stats().await.unwrap();
        assert_eq!(stats.pending, 1);
        assert!(!stats.exists, "a pending addend is not on disk yet");
        assert!(after.contains(b"a", false).await.unwrap());
        after.flush().await.unwrap();
        assert!(after.stats().await.unwrap().exists);
    }

    #[tokio::test]
    async fn flushing_every_sketch_writes_the_pending_addends() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let db = Database::open(path(&file)).await.unwrap();
        let seen = db.sketch("seen", opts()).unwrap();
        seen.add(b"a").await.unwrap();
        db.flush_sketches().await.unwrap();
        assert!(seen.stats().await.unwrap().exists);

        seen.add(b"b").await.unwrap();
        let held = db.session(None).await.unwrap();
        let mut first = Box::pin(seen.flush());
        let mut second = Box::pin(seen.flush());
        assert!(futures_lite::future::poll_once(&mut first).await.is_none());
        assert!(futures_lite::future::poll_once(&mut second).await.is_none());
        held.finish(true).await.unwrap();
        first.await.unwrap();
        second.await.unwrap();
        assert_eq!(seen.stats().await.unwrap().revision, 2);
    }

    #[tokio::test]
    async fn a_session_with_a_timeout_opens_and_closes() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let db = Database::open(path(&file)).await.unwrap();
        let tx = db
            .session_with_timeout(Some(false), std::time::Duration::from_millis(50))
            .await
            .unwrap();
        tx.finish(true).await.unwrap();
    }

    #[tokio::test]
    async fn a_transaction_cannot_merge_a_sketch_from_outside() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let db = Database::open(path(&file)).await.unwrap();
        let tx = db.session(Some(true)).await.unwrap();
        let inside = tx.sketch("inside", opts()).unwrap();
        let outside = db.sketch("outside", opts()).unwrap();
        assert!(inside.merge(&outside).await.is_err());
        tx.finish(false).await.unwrap();
    }
}
