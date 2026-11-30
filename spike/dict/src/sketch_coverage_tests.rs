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
